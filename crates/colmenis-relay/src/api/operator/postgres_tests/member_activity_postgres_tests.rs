//! Colmenis addition: `/operator/members/activity` and
//! `/operator/channel-members/remove`.

mod postgres_tests {
    use super::super::*;
    use colmenis_core::channel::{ChannelType, ChannelVisibility};

    const ACTIVITY: &str = "/operator/members/activity";
    const REMOVE: &str = "/operator/channel-members/remove";

    async fn post(
        state: &Arc<AppState>,
        operator: &Keys,
        path: &str,
        body: Value,
    ) -> axum::response::Response {
        signed_operator_request(
            state.clone(),
            operator,
            "POST",
            path,
            Some(body.to_string()),
        )
        .await
    }

    /// The refusal's text, after checking its status and stable code.
    async fn error(response: axum::response::Response, status: StatusCode, code: &str) -> String {
        assert_eq!(response.status(), status);
        let json = read_json(response).await;
        assert_eq!(json["code"], code, "{json}");
        json["error"].as_str().expect("error text").to_owned()
    }

    /// A provisioned community owned by `owner`.
    async fn community(
        state: &Arc<AppState>,
        operator: &Keys,
        owner: &Keys,
    ) -> (CommunityId, String) {
        let host = format!("community-{}.example", Uuid::new_v4().simple());
        assert_eq!(
            provision_community(state.clone(), operator, &host, owner)
                .await
                .status(),
            StatusCode::OK
        );
        let id = state
            .db
            .lookup_community_by_host(&host)
            .await
            .expect("lookup community")
            .expect("community exists")
            .id;
        (id, host)
    }

    /// An open stream created, and so owned, by `owner`.
    async fn channel(state: &AppState, community: CommunityId, owner: &Keys, name: &str) -> Uuid {
        state
            .db
            .create_channel(
                community,
                name,
                ChannelType::Stream,
                ChannelVisibility::Open,
                None,
                &owner.public_key().to_bytes(),
                None,
            )
            .await
            .expect("create channel")
            .id
    }

    async fn join(
        state: &AppState,
        community: CommunityId,
        channel: Uuid,
        keys: &Keys,
        role: &str,
    ) {
        sqlx::query(
            "INSERT INTO channel_members (community_id, channel_id, pubkey, role) \
             VALUES ($1, $2, $3, $4::member_role)",
        )
        .bind(community.as_uuid())
        .bind(channel)
        .bind(keys.public_key().to_bytes().as_slice())
        .bind(role)
        .execute(state.db.pool())
        .await
        .expect("join channel");
    }

    /// Store a `kind` event by `keys` in `channel`, created `ago` seconds ago.
    async fn message(
        state: &AppState,
        community: CommunityId,
        channel: Uuid,
        keys: &Keys,
        kind: u16,
        ago: u64,
    ) -> nostr::Event {
        let created_at = chrono::Utc::now().timestamp().unsigned_abs() - ago;
        let event = EventBuilder::new(Kind::Custom(kind), Uuid::new_v4().to_string())
            .tags([Tag::parse(["h", &channel.to_string()]).expect("h tag")])
            .custom_created_at(nostr::Timestamp::from(created_at))
            .sign_with_keys(keys)
            .expect("sign event");
        state
            .db
            .insert_event(community, &event, Some(channel))
            .await
            .expect("insert event");
        event
    }

    fn rfc3339(event: &nostr::Event) -> String {
        chrono::DateTime::from_timestamp(
            i64::try_from(event.created_at.as_secs()).expect("secs"),
            0,
        )
        .expect("timestamp")
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn member_activity_requires_an_operator_and_one_to_a_hundred_distinct_keys() {
        let operator = Keys::generate();
        let Some(state) = operator_test_state(std::slice::from_ref(&operator)).await else {
            return;
        };
        let key = Keys::generate().public_key().to_hex();

        error(
            post(
                &state,
                &Keys::generate(),
                ACTIVITY,
                serde_json::json!({ "pubkeys": [key] }),
            )
            .await,
            StatusCode::FORBIDDEN,
            "not_operator",
        )
        .await;
        let unsigned = operator_request_with_auth(
            state.clone(),
            "POST",
            ACTIVITY,
            Some(serde_json::json!({ "pubkeys": [key] }).to_string()),
            "Nostr e30=".to_owned(),
        )
        .await;
        assert_eq!(unsigned.status(), StatusCode::UNAUTHORIZED);

        let hundred_and_one: Vec<String> = (0..101)
            .map(|_| Keys::generate().public_key().to_hex())
            .collect();
        for body in [
            serde_json::json!({ "pubkeys": [] }),
            serde_json::json!({ "pubkeys": hundred_and_one }),
            serde_json::json!({ "pubkeys": ["not-a-pubkey"] }),
            serde_json::json!({ "pubkeys": [&key[..63]] }),
            serde_json::json!({ "pubkeys": [key, key.to_uppercase()] }),
            serde_json::json!({ "pubkeys": [key], "extra": true }),
            serde_json::json!({}),
        ] {
            error(
                post(&state, &operator, ACTIVITY, body.clone()).await,
                StatusCode::BAD_REQUEST,
                "invalid_request",
            )
            .await;
        }

        let hundred: Vec<String> = (0..100)
            .map(|_| Keys::generate().public_key().to_hex())
            .collect();
        let response = post(
            &state,
            &operator,
            ACTIVITY,
            serde_json::json!({ "pubkeys": hundred }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let json = read_json(response).await;
        let members = json["members"].as_array().expect("members");
        assert_eq!(members.len(), 100);
        for (member, pubkey) in members.iter().zip(&hundred) {
            assert_eq!(
                member,
                &serde_json::json!({
                    "pubkey": pubkey,
                    "messages": 0,
                    "channels": [],
                    "channels_truncated": false,
                })
            );
        }
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn member_activity_reports_live_channels_and_message_counts() {
        let operator = Keys::generate();
        let Some(state) = operator_test_state(std::slice::from_ref(&operator)).await else {
            return;
        };
        let [owner, agent, crowded] = std::array::from_fn(|_| Keys::generate());
        let (community, host) = community(&state, &operator, &owner).await;
        let busy = channel(&state, community, &owner, "busy").await;
        let quiet = channel(&state, community, &owner, "quiet").await;
        let left = channel(&state, community, &owner, "left").await;
        let gone = channel(&state, community, &owner, "gone").await;
        for channel in [busy, quiet, left, gone] {
            join(&state, community, channel, &agent, "bot").await;
        }
        message(&state, community, busy, &agent, 9, 40).await;
        let latest = message(&state, community, busy, &agent, 45001, 30).await;
        let deleted = message(&state, community, busy, &agent, 9, 20).await;
        sqlx::query("UPDATE events SET deleted_at = now() WHERE community_id = $1 AND id = $2")
            .bind(community.as_uuid())
            .bind(deleted.id.as_bytes().as_slice())
            .execute(state.db.pool())
            .await
            .expect("delete event");
        message(&state, community, left, &agent, 9, 10).await;
        let newest = message(&state, community, gone, &agent, 7, 5).await;
        sqlx::query(
            "UPDATE channel_members SET removed_at = now() \
             WHERE community_id = $1 AND channel_id = $2",
        )
        .bind(community.as_uuid())
        .bind(left)
        .execute(state.db.pool())
        .await
        .expect("leave channel");
        sqlx::query("UPDATE channels SET deleted_at = now() WHERE community_id = $1 AND id = $2")
            .bind(community.as_uuid())
            .bind(gone)
            .execute(state.db.pool())
            .await
            .expect("delete channel");
        sqlx::query(
            "INSERT INTO users (community_id, pubkey, display_name) VALUES ($1, $2, 'Build agent')",
        )
        .bind(community.as_uuid())
        .bind(agent.public_key().to_bytes().as_slice())
        .execute(state.db.pool())
        .await
        .expect("insert profile");
        for index in 0..51 {
            let channel = channel(&state, community, &owner, &format!("room-{index}")).await;
            join(&state, community, channel, &crowded, "member").await;
        }

        let response = post(
            &state,
            &operator,
            ACTIVITY,
            serde_json::json!({
                "pubkeys": [crowded.public_key().to_hex(), agent.public_key().to_hex()],
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let json = read_json(response).await;
        let members = json["members"].as_array().expect("members");
        assert_eq!(members.len(), 2);

        let crowded_entry = &members[0];
        assert_eq!(crowded_entry["pubkey"], crowded.public_key().to_hex());
        assert_eq!(
            crowded_entry["channels"]
                .as_array()
                .expect("channels")
                .len(),
            50
        );
        assert_eq!(crowded_entry["channels_truncated"], true);
        assert!(crowded_entry.get("last_event_at").is_none());

        let agent_entry = &members[1];
        assert_eq!(agent_entry["pubkey"], agent.public_key().to_hex());
        assert_eq!(agent_entry["display_name"], "Build agent");
        // Any kind, in a deleted channel too.
        assert_eq!(agent_entry["last_event_at"], rfc3339(&newest));
        assert_eq!(agent_entry["messages"], 2);
        assert_eq!(agent_entry["channels_truncated"], false);
        let channels = agent_entry["channels"].as_array().expect("channels");
        assert_eq!(channels.len(), 2, "{channels:?}");
        assert_eq!(channels[0]["community_host"], host);
        assert_eq!(channels[0]["channel_id"], busy.to_string());
        assert_eq!(channels[0]["channel_name"], "busy");
        assert_eq!(channels[0]["role"], "bot");
        assert_eq!(channels[0]["messages"], 2);
        assert_eq!(channels[0]["last_message_at"], rfc3339(&latest));
        let joined_at = channels[0]["joined_at"].as_str().expect("joined_at");
        assert!(
            chrono::DateTime::parse_from_rfc3339(joined_at).is_ok() && joined_at.ends_with('Z'),
            "{joined_at}"
        );
        assert_eq!(channels[1]["channel_id"], quiet.to_string());
        assert_eq!(channels[1]["messages"], 0);
        assert!(channels[1].get("last_message_at").is_none());

        // Archived communities are not listed.
        archive_for_owner_deletion(&state, &host, &owner).await;
        let response = post(
            &state,
            &operator,
            ACTIVITY,
            serde_json::json!({ "pubkeys": [agent.public_key().to_hex()] }),
        )
        .await;
        let json = read_json(response).await;
        assert_eq!(json["members"][0]["channels"], serde_json::json!([]));
        assert_eq!(json["members"][0]["messages"], 0);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn operator_removes_a_channel_member_with_kick_effects() {
        let operator = Keys::generate();
        let Some(state) = operator_test_state(std::slice::from_ref(&operator)).await else {
            return;
        };
        let [owner, agent] = std::array::from_fn(|_| Keys::generate());
        let (community, host) = community(&state, &operator, &owner).await;
        let general = channel(&state, community, &owner, "general").await;
        join(&state, community, general, &agent, "bot").await;
        let body = |host: &str, channel: Uuid, keys: &Keys| {
            serde_json::json!({
                "community_host": host,
                "channel_id": channel.to_string(),
                "pubkey": keys.public_key().to_hex(),
            })
        };

        error(
            post(
                &state,
                &Keys::generate(),
                REMOVE,
                body(&host, general, &agent),
            )
            .await,
            StatusCode::FORBIDDEN,
            "not_operator",
        )
        .await;
        let mut bad_pubkey = body(&host, general, &agent);
        bad_pubkey["pubkey"] = "xyz".into();
        let mut bad_channel = body(&host, general, &agent);
        bad_channel["channel_id"] = "not-a-uuid".into();
        let mut bad_host = body(&host, general, &agent);
        bad_host["community_host"] = "".into();
        for request in [bad_pubkey, bad_channel, bad_host] {
            error(
                post(&state, &operator, REMOVE, request).await,
                StatusCode::BAD_REQUEST,
                "invalid_request",
            )
            .await;
        }
        error(
            post(
                &state,
                &operator,
                REMOVE,
                body("unknown.example", general, &agent),
            )
            .await,
            StatusCode::NOT_FOUND,
            "community_not_found",
        )
        .await;
        error(
            post(
                &state,
                &operator,
                REMOVE,
                body(&host, Uuid::new_v4(), &agent),
            )
            .await,
            StatusCode::NOT_FOUND,
            "channel_not_found",
        )
        .await;

        let response = post(&state, &operator, REMOVE, body(&host, general, &agent)).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(
            read_json(response).await,
            serde_json::json!({ "status": "removed" })
        );
        let agent_bytes = agent.public_key().to_bytes();
        assert!(!state
            .db
            .is_member(community, general, &agent_bytes)
            .await
            .expect("is member"));
        let removed_by: Option<Vec<u8>> = sqlx::query_scalar(
            "SELECT removed_by FROM channel_members \
             WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3",
        )
        .bind(community.as_uuid())
        .bind(general)
        .bind(agent_bytes.as_slice())
        .fetch_one(state.db.pool())
        .await
        .expect("read removal");
        assert_eq!(
            removed_by,
            Some(state.relay_keypair.public_key().to_bytes().to_vec())
        );
        // The removed member is told, as a moderation kick does.
        let notices: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM events WHERE community_id = $1 AND kind = $2 \
             AND tags @> $3::jsonb",
        )
        .bind(community.as_uuid())
        .bind(i32::try_from(colmenis_core::kind::KIND_MEMBER_REMOVED_NOTIFICATION).expect("kind"))
        .bind(serde_json::json!([["p", agent.public_key().to_hex()]]))
        .fetch_one(state.db.pool())
        .await
        .expect("count notices");
        assert_eq!(notices, 1);

        let response = post(&state, &operator, REMOVE, body(&host, general, &agent)).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            read_json(response).await,
            serde_json::json!({ "status": "not_member" })
        );

        // The channel's only owner stays.
        error(
            post(&state, &operator, REMOVE, body(&host, general, &owner)).await,
            StatusCode::CONFLICT,
            "last_owner",
        )
        .await;
        assert!(state
            .db
            .is_member(community, general, &owner.public_key().to_bytes())
            .await
            .expect("owner stays"));
    }
}

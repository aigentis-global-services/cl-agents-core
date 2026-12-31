//! Colmenis addition: `/operator/channels/linked`, the linked-channel mark
//! BuilderLab sets on a host channel (linked channels ADR D136, COL-517), and
//! the linked fields of `GET /operator/channel-members`.

mod postgres_tests {
    use super::super::*;
    use colmenis_core::channel::{ChannelType, ChannelVisibility};

    const LINKED: &str = "/operator/channels/linked";
    const MEMBERS: &str = "/operator/channel-members";
    const ACTOR: &str = "x-colmenis-actor";

    async fn linked_state(operator: &Keys) -> Option<Arc<AppState>> {
        operator_test_state_configured(
            std::slice::from_ref(operator),
            None,
            "redis://127.0.0.1:1",
            |_| {},
        )
        .await
    }

    /// A POST to the linked route with an explicit `Authorization` value and
    /// `actors` as `x-colmenis-actor` values.
    async fn post_with_auth(
        state: &Arc<AppState>,
        body: &str,
        auth: String,
        actors: &[&str],
    ) -> axum::response::Response {
        let mut request = Request::builder()
            .method("POST")
            .uri(LINKED)
            .header(header::HOST, INGRESS_HOST)
            .header(header::AUTHORIZATION, auth)
            .header(header::CONTENT_TYPE, "application/json");
        for actor in actors {
            request = request.header(ACTOR, *actor);
        }
        build_router(state.clone())
            .oneshot(request.body(Body::from(body.to_owned())).expect("request"))
            .await
            .expect("response")
    }

    async fn post_as(
        state: &Arc<AppState>,
        signer: &Keys,
        body: Value,
        actors: &[&str],
    ) -> axum::response::Response {
        let body = body.to_string();
        let url = format!("http://{INGRESS_HOST}{LINKED}");
        let auth = nip98_auth_header(signer, &url, "POST", Some(body.as_bytes()));
        post_with_auth(state, &body, auth, actors).await
    }

    async fn post(state: &Arc<AppState>, operator: &Keys, body: Value) -> axum::response::Response {
        post_as(state, operator, body, &[&Uuid::new_v4().to_string()]).await
    }

    fn body(host: &str, channel: Uuid, linked: bool, knowledge: Option<bool>) -> Value {
        let mut body = serde_json::json!({
            "community_host": host,
            "channel_id": channel,
            "linked": linked,
        });
        if let Some(knowledge) = knowledge {
            body["community_knowledge"] = knowledge.into();
        }
        body
    }

    async fn ok(response: axum::response::Response) -> Value {
        let status = response.status();
        let json = read_json(response).await;
        assert_eq!(status, StatusCode::OK, "{json}");
        json
    }

    async fn error(response: axum::response::Response, status: StatusCode, code: &str) {
        assert_eq!(response.status(), status);
        let json = read_json(response).await;
        assert_eq!(json["code"], code, "{json}");
        assert!(json["error"].is_string(), "{json}");
    }

    async fn community(
        state: &Arc<AppState>,
        operator: &Keys,
        owner: &Keys,
    ) -> (CommunityId, String) {
        let host = format!("channel-linked-{}.example", Uuid::new_v4().simple());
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

    /// A new open stream channel of `community`, owned by `owner`.
    async fn channel(state: &Arc<AppState>, community: CommunityId, owner: &Keys) -> Uuid {
        let owner = owner.public_key().to_bytes();
        state
            .db
            .ensure_user(community, &owner)
            .await
            .expect("owner user");
        state
            .db
            .create_channel(
                community,
                &format!("linked-{}", Uuid::new_v4().simple()),
                ChannelType::Stream,
                ChannelVisibility::Open,
                None,
                &owner,
                None,
            )
            .await
            .expect("channel")
            .id
    }

    /// The `linked` tags of the channel's live kind:39000.
    async fn published(state: &Arc<AppState>, community: CommunityId, channel: Uuid) -> Value {
        let events = state
            .db
            .query_events(&colmenis_db::event::EventQuery {
                kinds: Some(vec![39000]),
                d_tag: Some(channel.to_string()),
                limit: Some(1),
                ..colmenis_db::event::EventQuery::for_community(community)
            })
            .await
            .expect("query kind:39000");
        let event = events.first().expect("a live kind:39000");
        Value::Array(
            event
                .event
                .tags
                .iter()
                .map(|tag| tag.as_slice().to_vec())
                .filter(|tag| tag[0] == "linked")
                .map(|tag| serde_json::json!(tag))
                .collect(),
        )
    }

    async fn members(state: &Arc<AppState>, operator: &Keys, channel: Uuid) -> Value {
        ok(signed_operator_request(
            state.clone(),
            operator,
            "GET",
            &format!("{MEMBERS}?channel_id={channel}"),
            None,
        )
        .await)
        .await
    }

    /// Mark, change and unmark: each change republishes kind:39000 with the
    /// tag, a repeat is `unchanged`, and `GET /operator/channel-members`
    /// reports the name, type and mark. Mutation: skip the republish, or
    /// publish the tag regardless of the mark → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn the_mark_is_set_idempotently_and_published_on_kind_39000() {
        let operator = Keys::generate();
        let Some(state) = linked_state(&operator).await else {
            return;
        };
        let owner = Keys::generate();
        let (community, host) = community(&state, &operator, &owner).await;
        let channel = channel(&state, community, &owner).await;

        let listed = members(&state, &operator, channel).await;
        assert_eq!(listed["channel_type"], "stream", "{listed}");
        assert!(listed["name"]
            .as_str()
            .expect("name")
            .starts_with("linked-"));
        assert_eq!(listed["linked"], false);
        assert_eq!(listed["community_knowledge"], false);

        let json = ok(post(&state, &operator, body(&host, channel, true, None)).await).await;
        assert_eq!(
            json,
            serde_json::json!({
                "status": "updated",
                "community_host": host,
                "channel_id": channel.to_string(),
                "linked": true,
                "community_knowledge": false,
            })
        );
        assert_eq!(
            published(&state, community, channel).await,
            serde_json::json!([["linked"]])
        );
        let listed = members(&state, &operator, channel).await;
        assert_eq!(listed["linked"], true);
        assert_eq!(listed["community_knowledge"], false);

        let json = ok(post(&state, &operator, body(&host, channel, true, Some(false))).await).await;
        assert_eq!(json["status"], "unchanged", "{json}");

        let json = ok(post(&state, &operator, body(&host, channel, true, Some(true))).await).await;
        assert_eq!(json["status"], "updated", "{json}");
        assert_eq!(json["community_knowledge"], true);
        assert_eq!(
            published(&state, community, channel).await,
            serde_json::json!([["linked", "community_knowledge"]])
        );
        let listed = members(&state, &operator, channel).await;
        assert_eq!(listed["community_knowledge"], true);

        // community_knowledge is ignored without linked.
        let json = ok(post(&state, &operator, body(&host, channel, false, Some(true))).await).await;
        assert_eq!(json["status"], "updated", "{json}");
        assert_eq!(json["linked"], false);
        assert_eq!(json["community_knowledge"], false);
        assert_eq!(
            published(&state, community, channel).await,
            serde_json::json!([])
        );
        let listed = members(&state, &operator, channel).await;
        assert_eq!(listed["linked"], false);
        assert_eq!(listed["community_knowledge"], false);

        let json = ok(post(&state, &operator, body(&host, channel, false, None)).await).await;
        assert_eq!(json["status"], "unchanged", "{json}");
    }

    /// A retry after the republish was lost publishes the mark again: the
    /// stored mark is unchanged, but the live kind:39000 lacks the tag.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn an_unchanged_mark_is_republished_when_kind_39000_lacks_it() {
        let operator = Keys::generate();
        let Some(state) = linked_state(&operator).await else {
            return;
        };
        let owner = Keys::generate();
        let (community, host) = community(&state, &operator, &owner).await;
        let channel = channel(&state, community, &owner).await;
        // Stored, but never published (as if the republish had failed).
        let write = state
            .db
            .set_channel_linked(
                community,
                channel,
                &operator.public_key().to_bytes(),
                colmenis_db::channel::LinkedMark::new(true, false),
            )
            .await
            .expect("store the mark");
        assert!(matches!(
            write,
            colmenis_db::channel_files::LinkedWrite::Updated { .. }
        ));

        let json = ok(post(&state, &operator, body(&host, channel, true, None)).await).await;
        assert_eq!(json["status"], "unchanged", "{json}");
        assert_eq!(
            published(&state, community, channel).await,
            serde_json::json!([["linked"]])
        );
    }

    /// COL-523 (a): only operators set the mark, with an actor, a valid body
    /// and a fresh signature. Nothing refused changes it.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn the_route_requires_an_operator_an_actor_a_valid_body_and_a_fresh_signature() {
        let operator = Keys::generate();
        let Some(mut state) = linked_state(&operator).await else {
            return;
        };
        Arc::get_mut(&mut state).expect("unique state").nip98_replay =
            Arc::new(SeenOnceReplayGuard(Mutex::new(HashSet::new())));
        let owner = Keys::generate();
        let (community, host) = community(&state, &operator, &owner).await;
        let channel = channel(&state, community, &owner).await;
        let actor = Uuid::new_v4().to_string();

        // Not an operator: neither a stranger nor the community's owner.
        for signer in [&Keys::generate(), &owner] {
            error(
                post_as(&state, signer, body(&host, channel, true, None), &[&actor]).await,
                StatusCode::FORBIDDEN,
                "not_operator",
            )
            .await;
        }
        error(
            post_as(&state, &operator, body(&host, channel, true, None), &[]).await,
            StatusCode::BAD_REQUEST,
            "actor_required",
        )
        .await;
        error(
            // A body no earlier request signed: the replay guard sees each
            // NIP-98 event once, and events signed in the same second with
            // the same body share an id.
            post_as(
                &state,
                &operator,
                body(&host, channel, true, Some(false)),
                &["not-a-uuid"],
            )
            .await,
            StatusCode::BAD_REQUEST,
            "invalid_actor",
        )
        .await;
        let mut extra = body(&host, channel, true, None);
        extra["community_id"] = community.as_uuid().to_string().into();
        let mut missing = body(&host, channel, true, None);
        missing.as_object_mut().expect("object").remove("linked");
        let mut wrong_type = body(&host, channel, true, None);
        wrong_type["linked"] = "true".into();
        for invalid in [extra, missing, wrong_type] {
            error(
                post_as(&state, &operator, invalid, &[&actor]).await,
                StatusCode::BAD_REQUEST,
                "invalid_request",
            )
            .await;
        }

        // The same signed request twice: the second is a replay.
        let text = body(&host, channel, true, Some(true)).to_string();
        let auth = nip98_auth_header(
            &operator,
            &format!("http://{INGRESS_HOST}{LINKED}"),
            "POST",
            Some(text.as_bytes()),
        );
        ok(post_with_auth(&state, &text, auth.clone(), &[&actor]).await).await;
        let replayed = post_with_auth(&state, &text, auth, &[&actor]).await;
        assert_eq!(replayed.status(), StatusCode::UNAUTHORIZED);
        let json = ok(post(&state, &operator, body(&host, channel, false, None)).await).await;
        assert_eq!(json["status"], "updated", "{json}");
        let listed = members(&state, &operator, channel).await;
        assert_eq!(listed["linked"], false, "{listed}");
    }

    /// Unknown communities and channels are not found; DMs, group DMs and
    /// archived channels are refused, but an archived channel can be
    /// unmarked.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn dms_archived_and_unknown_channels_are_refused() {
        let operator = Keys::generate();
        let Some(state) = linked_state(&operator).await else {
            return;
        };
        let owner = Keys::generate();
        let (community, host) = community(&state, &operator, &owner).await;

        error(
            post(
                &state,
                &operator,
                body(
                    &format!("missing-{}.example", Uuid::new_v4().simple()),
                    Uuid::new_v4(),
                    true,
                    None,
                ),
            )
            .await,
            StatusCode::NOT_FOUND,
            "community_not_found",
        )
        .await;
        error(
            post(&state, &operator, body(&host, Uuid::new_v4(), true, None)).await,
            StatusCode::NOT_FOUND,
            "channel_not_found",
        )
        .await;
        // A channel of another community is not found on this host.
        let other_owner = Keys::generate();
        let (other, _) = self::community(&state, &operator, &other_owner).await;
        let foreign = channel(&state, other, &other_owner).await;
        error(
            post(&state, &operator, body(&host, foreign, true, None)).await,
            StatusCode::NOT_FOUND,
            "channel_not_found",
        )
        .await;

        // A DM, then a group DM (the relay stores both as `dm`).
        let dm = channel(&state, community, &owner).await;
        sqlx::query(
            "UPDATE channels SET channel_type = 'dm', visibility = 'private' \
             WHERE community_id = $1 AND id = $2",
        )
        .bind(community.as_uuid())
        .bind(dm)
        .execute(state.db.pool())
        .await
        .expect("make the channel a DM");
        for linked in [true, false] {
            error(
                post(&state, &operator, body(&host, dm, linked, None)).await,
                StatusCode::CONFLICT,
                "channel_refused",
            )
            .await;
        }
        let listed = members(&state, &operator, dm).await;
        assert_eq!(listed["channel_type"], "dm", "{listed}");
        for _ in 0..2 {
            let member = Keys::generate().public_key().to_bytes();
            sqlx::query(
                "INSERT INTO channel_members (community_id, channel_id, pubkey, role) \
                 VALUES ($1, $2, $3, 'member')",
            )
            .bind(community.as_uuid())
            .bind(dm)
            .bind(member.as_slice())
            .execute(state.db.pool())
            .await
            .expect("add a DM participant");
        }
        let listed = members(&state, &operator, dm).await;
        assert_eq!(listed["channel_type"], "group_dm", "{listed}");
        error(
            post(&state, &operator, body(&host, dm, true, None)).await,
            StatusCode::CONFLICT,
            "channel_refused",
        )
        .await;

        // Archived: cannot be marked, can be unmarked.
        let archived = channel(&state, community, &owner).await;
        ok(post(&state, &operator, body(&host, archived, true, None)).await).await;
        sqlx::query("UPDATE channels SET archived_at = now() WHERE community_id = $1 AND id = $2")
            .bind(community.as_uuid())
            .bind(archived)
            .execute(state.db.pool())
            .await
            .expect("archive the channel");
        error(
            post(&state, &operator, body(&host, archived, true, Some(true))).await,
            StatusCode::CONFLICT,
            "channel_refused",
        )
        .await;
        let json = ok(post(&state, &operator, body(&host, archived, false, None)).await).await;
        assert_eq!(json["status"], "updated", "{json}");
    }
}

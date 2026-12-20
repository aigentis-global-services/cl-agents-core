//! Colmenis addition: `/operator/channel-members/upsert`, the actor on
//! `/operator/channel-members/remove`, and owner-quota exemption for
//! organization steward keys.

mod postgres_tests {
    use super::super::*;
    use colmenis_core::channel::{ChannelType, ChannelVisibility};

    const UPSERT: &str = "/operator/channel-members/upsert";
    const REMOVE: &str = "/operator/channel-members/remove";
    const TRANSFER: &str = "/operator/communities/transfer";
    const ACTOR: &str = "x-colmenis-actor";

    async fn roster_state(operator: &Keys) -> Option<Arc<AppState>> {
        operator_test_state_configured(
            std::slice::from_ref(operator),
            None,
            "redis://127.0.0.1:1",
            |config| config.community_guests = true,
        )
        .await
    }

    /// A signed operator POST carrying `actors` as `x-colmenis-actor` values.
    async fn post_as(
        state: &Arc<AppState>,
        operator: &Keys,
        path: &str,
        body: Value,
        actors: &[&str],
    ) -> axum::response::Response {
        let body = body.to_string();
        let url = format!("http://{INGRESS_HOST}{path}");
        let auth = nip98_auth_header(operator, &url, "POST", Some(body.as_bytes()));
        let mut request = Request::builder()
            .method("POST")
            .uri(path)
            .header(header::HOST, INGRESS_HOST)
            .header(header::AUTHORIZATION, auth)
            .header(header::CONTENT_TYPE, "application/json");
        for actor in actors {
            request = request.header(ACTOR, *actor);
        }
        build_router(state.clone())
            .oneshot(request.body(Body::from(body)).expect("request"))
            .await
            .expect("response")
    }

    async fn post(
        state: &Arc<AppState>,
        operator: &Keys,
        path: &str,
        body: Value,
        actor: Uuid,
    ) -> axum::response::Response {
        post_as(state, operator, path, body, &[&actor.to_string()]).await
    }

    async fn error(response: axum::response::Response, status: StatusCode, code: &str) {
        assert_eq!(response.status(), status);
        let json = read_json(response).await;
        assert_eq!(json["code"], code, "{json}");
    }

    async fn ok(response: axum::response::Response) -> Value {
        assert_eq!(response.status(), StatusCode::OK);
        read_json(response).await
    }

    async fn community(
        state: &Arc<AppState>,
        operator: &Keys,
        owner: &Keys,
    ) -> (CommunityId, String) {
        let host = format!("channel-roster-{}.example", Uuid::new_v4().simple());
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

    async fn private_channel(state: &AppState, community: CommunityId, owner: &Keys) -> Uuid {
        state
            .db
            .create_channel(
                community,
                &format!("private-{}", Uuid::new_v4().simple()),
                ChannelType::Stream,
                ChannelVisibility::Private,
                None,
                &owner.public_key().to_bytes(),
                None,
            )
            .await
            .expect("create channel")
            .id
    }

    fn body(host: &str, channel: Uuid, keys: &Keys) -> Value {
        serde_json::json!({
            "community_host": host,
            "channel_id": channel.to_string(),
            "pubkey": keys.public_key().to_hex(),
        })
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn channel_upsert_grants_a_guest_a_private_channel_idempotently() {
        let operator = Keys::generate();
        let Some(state) = roster_state(&operator).await else {
            return;
        };
        let owner = Keys::generate();
        let (community, host) = community(&state, &operator, &owner).await;
        let channel = private_channel(&state, community, &owner).await;
        let guest = Keys::generate();
        let guest_bytes = guest.public_key().to_bytes();
        let actor = Uuid::new_v4();

        // Operator auth, the actor header and the body are checked.
        error(
            post(
                &state,
                &Keys::generate(),
                UPSERT,
                body(&host, channel, &guest),
                actor,
            )
            .await,
            StatusCode::FORBIDDEN,
            "not_operator",
        )
        .await;
        error(
            post_as(&state, &operator, UPSERT, body(&host, channel, &guest), &[]).await,
            StatusCode::BAD_REQUEST,
            "actor_required",
        )
        .await;
        let mut owner_role = body(&host, channel, &guest);
        owner_role["role"] = "owner".into();
        error(
            post(&state, &operator, UPSERT, owner_role, actor).await,
            StatusCode::BAD_REQUEST,
            "invalid_request",
        )
        .await;

        // The key needs a roster row first.
        error(
            post(
                &state,
                &operator,
                UPSERT,
                body(&host, channel, &guest),
                actor,
            )
            .await,
            StatusCode::CONFLICT,
            "not_member",
        )
        .await;
        assert!(!state
            .db
            .is_member(community, channel, &guest_bytes)
            .await
            .expect("is member"));
        let roster = ok(post(
            &state,
            &operator,
            "/operator/members/upsert",
            serde_json::json!({
                "community_host": host,
                "pubkey": guest.public_key().to_hex(),
                "role": "guest",
            }),
            actor,
        )
        .await)
        .await;
        assert_eq!(roster["status"], "created", "{roster}");
        error(
            post(
                &state,
                &operator,
                UPSERT,
                body(&host, Uuid::new_v4(), &guest),
                actor,
            )
            .await,
            StatusCode::NOT_FOUND,
            "channel_not_found",
        )
        .await;

        // The role defaults to member.
        let json = ok(post(
            &state,
            &operator,
            UPSERT,
            body(&host, channel, &guest),
            actor,
        )
        .await)
        .await;
        assert_eq!(json["status"], "added", "{json}");
        assert_eq!(json["role"], "member", "{json}");
        assert!(state
            .db
            .is_member(community, channel, &guest_bytes)
            .await
            .expect("is member"));
        let again = ok(post(
            &state,
            &operator,
            UPSERT,
            body(&host, channel, &guest),
            actor,
        )
        .await)
        .await;
        assert_eq!(again["status"], "unchanged", "{again}");
        let mut read_only = body(&host, channel, &guest);
        read_only["role"] = "guest".into();
        let changed = ok(post(&state, &operator, UPSERT, read_only, actor).await).await;
        assert_eq!(changed["status"], "updated", "{changed}");
        assert_eq!(changed["previous_role"], "member", "{changed}");

        // The last owner keeps its role.
        let mut demote = body(&host, channel, &owner);
        demote["role"] = "member".into();
        error(
            post(&state, &operator, UPSERT, demote, actor).await,
            StatusCode::CONFLICT,
            "last_owner",
        )
        .await;

        // Removal takes the actor, is idempotent, and takes the access away.
        let removed = ok(post(
            &state,
            &operator,
            REMOVE,
            body(&host, channel, &guest),
            actor,
        )
        .await)
        .await;
        assert_eq!(removed["status"], "removed", "{removed}");
        assert!(!state
            .db
            .is_member(community, channel, &guest_bytes)
            .await
            .expect("is member"));
        let again = ok(post(
            &state,
            &operator,
            REMOVE,
            body(&host, channel, &guest),
            actor,
        )
        .await)
        .await;
        assert_eq!(again["status"], "not_member", "{again}");
        error(
            post_as(
                &state,
                &operator,
                REMOVE,
                body(&host, channel, &guest),
                &["nope"],
            )
            .await,
            StatusCode::BAD_REQUEST,
            "invalid_actor",
        )
        .await;
    }

    /// `COLMENIS_REQUIRE_OPERATOR_ACTOR=true` makes the actor required on
    /// channel-member removal; off (the default) it stays optional.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn channel_removal_requires_the_actor_only_when_configured() {
        let operator = Keys::generate();
        for required in [false, true] {
            let Some(state) = operator_test_state_configured(
                std::slice::from_ref(&operator),
                None,
                "redis://127.0.0.1:1",
                |config| {
                    config.community_guests = true;
                    config.require_operator_actor = required;
                },
            )
            .await
            else {
                return;
            };
            let owner = Keys::generate();
            let (community, host) = community(&state, &operator, &owner).await;
            let channel = private_channel(&state, community, &owner).await;
            let member = Keys::generate();
            let remove = || body(&host, channel, &member);
            let response = post_as(&state, &operator, REMOVE, remove(), &[]).await;
            if required {
                error(response, StatusCode::BAD_REQUEST, "actor_required").await;
            } else {
                assert_eq!(ok(response).await["status"], "not_member");
            }
            let with_actor =
                ok(post(&state, &operator, REMOVE, remove(), Uuid::new_v4()).await).await;
            assert_eq!(with_actor["status"], "not_member", "{with_actor}");
        }
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn an_exempt_transfer_gives_a_steward_key_more_communities_than_the_owner_quota() {
        let operator = Keys::generate();
        let Some(state) = roster_state(&operator).await else {
            return;
        };
        let owner = Keys::generate();
        let (community_id, _) = community(&state, &operator, &owner).await;
        let steward = Keys::generate();
        for _ in 0..colmenis_db::relay_members::MAX_LIFETIME_COMMUNITIES_PER_OWNER {
            let other = Uuid::new_v4();
            sqlx::query("INSERT INTO communities(id, host) VALUES ($1, $2)")
                .bind(other)
                .bind(format!("owned-{}.example", other.simple()))
                .execute(state.db.pool())
                .await
                .expect("insert community");
            sqlx::query(
                "INSERT INTO relay_members (community_id, pubkey, role) VALUES ($1, $2, 'owner')",
            )
            .bind(other)
            .bind(steward.public_key().to_hex())
            .execute(state.db.pool())
            .await
            .expect("insert owner row");
        }
        let transfer = |exempt: Option<Value>| {
            let mut body = serde_json::json!({
                "community_id": community_id.as_uuid().to_string(),
                "new_owner_pubkey": steward.public_key().to_hex(),
                "expected_owner_pubkey": owner.public_key().to_hex(),
                "previous_owner_role": "admin",
            });
            if let Some(exempt) = exempt {
                body["exempt_owner_quota"] = exempt;
            }
            body
        };

        let refused = post(&state, &operator, TRANSFER, transfer(None), Uuid::new_v4()).await;
        assert_eq!(refused.status(), StatusCode::CONFLICT);
        let refused = post(
            &state,
            &operator,
            TRANSFER,
            transfer(Some("yes".into())),
            Uuid::new_v4(),
        )
        .await;
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
        let json = ok(post(
            &state,
            &operator,
            TRANSFER,
            transfer(Some(true.into())),
            Uuid::new_v4(),
        )
        .await)
        .await;
        assert_eq!(json["status"], "transferred", "{json}");
    }
}

//! Colmenis addition: `/operator/members/upsert`, `/operator/members/remove`
//! and the transfer options BuilderLab uses for organization steward keys.

mod postgres_tests {
    use super::super::*;
    use colmenis_core::channel::{ChannelType, ChannelVisibility};

    const UPSERT: &str = "/operator/members/upsert";
    const REMOVE: &str = "/operator/members/remove";
    const TRANSFER: &str = "/operator/communities/transfer";
    const ACTOR: &str = "x-colmenis-actor";

    /// An operator test state; `guests` turns on `COLMENIS_COMMUNITY_GUESTS`.
    async fn roster_state(operator: &Keys, guests: bool) -> Option<Arc<AppState>> {
        operator_test_state_configured(
            std::slice::from_ref(operator),
            None,
            "redis://127.0.0.1:1",
            |config| config.community_guests = guests,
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

    /// The refusal's text, after checking its status and stable code.
    async fn error(response: axum::response::Response, status: StatusCode, code: &str) -> String {
        assert_eq!(response.status(), status);
        let json = read_json(response).await;
        assert_eq!(json["code"], code, "{json}");
        json["error"].as_str().expect("error text").to_owned()
    }

    async fn ok(response: axum::response::Response) -> Value {
        assert_eq!(response.status(), StatusCode::OK);
        read_json(response).await
    }

    /// A provisioned community owned by `owner`.
    async fn community(
        state: &Arc<AppState>,
        operator: &Keys,
        owner: &Keys,
    ) -> (CommunityId, String) {
        let host = format!("roster-{}.example", Uuid::new_v4().simple());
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

    fn upsert_body(host: &str, keys: &Keys, role: &str) -> Value {
        serde_json::json!({
            "community_host": host,
            "pubkey": keys.public_key().to_hex(),
            "role": role,
        })
    }

    fn remove_body(host: &str, keys: &Keys) -> Value {
        serde_json::json!({
            "community_host": host,
            "pubkey": keys.public_key().to_hex(),
        })
    }

    /// `(role, created_by, updated_by)` of `keys` on the roster.
    async fn roster_row(
        state: &AppState,
        community: CommunityId,
        keys: &Keys,
    ) -> Option<(String, Option<Uuid>, Option<Uuid>)> {
        sqlx::query_as(
            "SELECT role, created_by, updated_by FROM relay_members \
             WHERE community_id = $1 AND pubkey = $2",
        )
        .bind(community.as_uuid())
        .bind(keys.public_key().to_hex())
        .fetch_optional(state.db.pool())
        .await
        .expect("read roster row")
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn roster_routes_require_an_operator_and_exactly_one_actor_uuid() {
        let operator = Keys::generate();
        let Some(state) = roster_state(&operator, true).await else {
            return;
        };
        let (_, host) = community(&state, &operator, &Keys::generate()).await;
        let key = Keys::generate();

        for (path, body) in [
            (UPSERT, upsert_body(&host, &key, "member")),
            (REMOVE, remove_body(&host, &key)),
        ] {
            error(
                post(
                    &state,
                    &Keys::generate(),
                    path,
                    body.clone(),
                    Uuid::new_v4(),
                )
                .await,
                StatusCode::FORBIDDEN,
                "not_operator",
            )
            .await;
            error(
                post_as(&state, &operator, path, body.clone(), &[]).await,
                StatusCode::BAD_REQUEST,
                "actor_required",
            )
            .await;
            error(
                post_as(&state, &operator, path, body.clone(), &["not-a-uuid"]).await,
                StatusCode::BAD_REQUEST,
                "invalid_actor",
            )
            .await;
            let (first, second) = (Uuid::new_v4().to_string(), Uuid::new_v4().to_string());
            error(
                post_as(&state, &operator, path, body.clone(), &[&first, &second]).await,
                StatusCode::BAD_REQUEST,
                "invalid_actor",
            )
            .await;
        }
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn upsert_validates_its_body_and_the_community() {
        let operator = Keys::generate();
        let Some(state) = roster_state(&operator, true).await else {
            return;
        };
        let (_, host) = community(&state, &operator, &Keys::generate()).await;
        let key = Keys::generate();
        let actor = Uuid::new_v4();

        for role in ["owner", "Guest", ""] {
            error(
                post(
                    &state,
                    &operator,
                    UPSERT,
                    upsert_body(&host, &key, role),
                    actor,
                )
                .await,
                StatusCode::BAD_REQUEST,
                "invalid_request",
            )
            .await;
        }
        let mut bad_key = upsert_body(&host, &key, "member");
        bad_key["pubkey"] = "abc".into();
        error(
            post(&state, &operator, UPSERT, bad_key, actor).await,
            StatusCode::BAD_REQUEST,
            "invalid_request",
        )
        .await;
        let mut extra = upsert_body(&host, &key, "member");
        extra["created_by"] = Uuid::new_v4().to_string().into();
        error(
            post(&state, &operator, UPSERT, extra, actor).await,
            StatusCode::BAD_REQUEST,
            "invalid_request",
        )
        .await;
        error(
            post(
                &state,
                &operator,
                UPSERT,
                upsert_body("missing.example", &key, "member"),
                actor,
            )
            .await,
            StatusCode::NOT_FOUND,
            "community_not_found",
        )
        .await;
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn upsert_refuses_the_guest_role_while_community_guests_are_off() {
        let operator = Keys::generate();
        let Some(state) = roster_state(&operator, false).await else {
            return;
        };
        let (community_id, host) = community(&state, &operator, &Keys::generate()).await;
        let key = Keys::generate();

        error(
            post(
                &state,
                &operator,
                UPSERT,
                upsert_body(&host, &key, "guest"),
                Uuid::new_v4(),
            )
            .await,
            StatusCode::FORBIDDEN,
            "community_guests_disabled",
        )
        .await;
        assert_eq!(roster_row(&state, community_id, &key).await, None);

        // Admins and members need no flag.
        let json = ok(post(
            &state,
            &operator,
            UPSERT,
            upsert_body(&host, &key, "member"),
            Uuid::new_v4(),
        )
        .await)
        .await;
        assert_eq!(json["status"], "created");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn upsert_is_idempotent_records_actors_and_never_touches_the_owner() {
        let operator = Keys::generate();
        let Some(state) = roster_state(&operator, true).await else {
            return;
        };
        let owner = Keys::generate();
        let (community_id, host) = community(&state, &operator, &owner).await;
        let key = Keys::generate();
        let creator = Uuid::new_v4();

        let created = ok(post(
            &state,
            &operator,
            UPSERT,
            upsert_body(&host, &key, "guest"),
            creator,
        )
        .await)
        .await;
        assert_eq!(created["status"], "created");
        assert_eq!(created["role"], "guest");
        assert_eq!(created["pubkey"], key.public_key().to_hex());
        assert_eq!(created["community_host"], host);

        let same = ok(post(
            &state,
            &operator,
            UPSERT,
            upsert_body(&host, &key, "guest"),
            Uuid::new_v4(),
        )
        .await)
        .await;
        assert_eq!(same["status"], "unchanged");

        let editor = Uuid::new_v4();
        let promoted = ok(post(
            &state,
            &operator,
            UPSERT,
            upsert_body(&host, &key, "member"),
            editor,
        )
        .await)
        .await;
        assert_eq!(promoted["status"], "updated");
        assert_eq!(promoted["previous_role"], "guest");
        assert_eq!(
            roster_row(&state, community_id, &key).await,
            Some(("member".to_owned(), Some(creator), Some(editor)))
        );

        error(
            post(
                &state,
                &operator,
                UPSERT,
                upsert_body(&host, &owner, "admin"),
                editor,
            )
            .await,
            StatusCode::CONFLICT,
            "owner_role",
        )
        .await;
        assert_eq!(
            roster_row(&state, community_id, &owner)
                .await
                .expect("owner row")
                .0,
            "owner"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_guest_upsert_takes_away_open_channel_access_at_once() {
        let operator = Keys::generate();
        let Some(state) = roster_state(&operator, true).await else {
            return;
        };
        let owner = Keys::generate();
        let (community_id, host) = community(&state, &operator, &owner).await;
        let open = state
            .db
            .create_channel(
                community_id,
                &format!("open-{}", Uuid::new_v4().simple()),
                ChannelType::Stream,
                ChannelVisibility::Open,
                None,
                &owner.public_key().to_bytes(),
                None,
            )
            .await
            .expect("create channel")
            .id;
        let key = Keys::generate();
        let key_bytes = key.public_key().to_bytes();
        let _ = ok(post(
            &state,
            &operator,
            UPSERT,
            upsert_body(&host, &key, "member"),
            Uuid::new_v4(),
        )
        .await)
        .await;
        // Warm the cache with the member's access, open channel included.
        assert!(state
            .get_accessible_channel_ids_cached(community_id, &key_bytes)
            .await
            .expect("member access")
            .contains(&open));

        let _ = ok(post(
            &state,
            &operator,
            UPSERT,
            upsert_body(&host, &key, "guest"),
            Uuid::new_v4(),
        )
        .await)
        .await;

        assert!(state
            .is_community_guest(community_id, &key_bytes)
            .await
            .expect("guest read"));
        assert!(!state
            .get_accessible_channel_ids_cached(community_id, &key_bytes)
            .await
            .expect("guest access")
            .contains(&open));
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn remove_takes_the_key_off_the_roster_idempotently_and_keeps_the_owner() {
        let operator = Keys::generate();
        let Some(state) = roster_state(&operator, true).await else {
            return;
        };
        let owner = Keys::generate();
        let (community_id, host) = community(&state, &operator, &owner).await;
        let key = Keys::generate();
        let _ = ok(post(
            &state,
            &operator,
            UPSERT,
            upsert_body(&host, &key, "guest"),
            Uuid::new_v4(),
        )
        .await)
        .await;

        let removed = ok(post(
            &state,
            &operator,
            REMOVE,
            remove_body(&host, &key),
            Uuid::new_v4(),
        )
        .await)
        .await;
        assert_eq!(removed["status"], "removed");
        assert_eq!(roster_row(&state, community_id, &key).await, None);
        assert!(!state
            .db
            .is_relay_member(community_id, &key.public_key().to_hex())
            .await
            .expect("membership read"));

        let again = ok(post(
            &state,
            &operator,
            REMOVE,
            remove_body(&host, &key),
            Uuid::new_v4(),
        )
        .await)
        .await;
        assert_eq!(again["status"], "not_member");

        error(
            post(
                &state,
                &operator,
                REMOVE,
                remove_body(&host, &owner),
                Uuid::new_v4(),
            )
            .await,
            StatusCode::CONFLICT,
            "owner_role",
        )
        .await;
        assert!(roster_row(&state, community_id, &owner).await.is_some());
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn transfer_keeps_the_former_owner_as_admin_on_request_and_records_the_actor() {
        let operator = Keys::generate();
        let Some(state) = roster_state(&operator, true).await else {
            return;
        };
        let owner = Keys::generate();
        let (community_id, _) = community(&state, &operator, &owner).await;
        let steward = Keys::generate();
        let actor = Uuid::new_v4();
        let body = serde_json::json!({
            "community_id": community_id.as_uuid().to_string(),
            "new_owner_pubkey": steward.public_key().to_hex(),
            "expected_owner_pubkey": owner.public_key().to_hex(),
            "previous_owner_role": "admin",
        });

        let json = ok(post(&state, &operator, TRANSFER, body, actor).await).await;

        assert_eq!(json["status"], "transferred");
        assert_eq!(json["previous_owner"], owner.public_key().to_hex());
        assert_eq!(
            roster_row(&state, community_id, &steward).await,
            Some(("owner".to_owned(), Some(actor), Some(actor)))
        );
        let former = roster_row(&state, community_id, &owner)
            .await
            .expect("former owner row");
        assert_eq!((former.0.as_str(), former.2), ("admin", Some(actor)));
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn transfer_validates_the_previous_owner_role_and_an_optional_actor() {
        let operator = Keys::generate();
        let Some(state) = roster_state(&operator, true).await else {
            return;
        };
        let owner = Keys::generate();
        let (community_id, _) = community(&state, &operator, &owner).await;
        let body = |role: &str| {
            serde_json::json!({
                "community_id": community_id.as_uuid().to_string(),
                "new_owner_pubkey": Keys::generate().public_key().to_hex(),
                "expected_owner_pubkey": owner.public_key().to_hex(),
                "previous_owner_role": role,
            })
        };

        let refused = post(&state, &operator, TRANSFER, body("guest"), Uuid::new_v4()).await;
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
        error(
            post_as(&state, &operator, TRANSFER, body("member"), &["nope"]).await,
            StatusCode::BAD_REQUEST,
            "invalid_actor",
        )
        .await;
        assert_eq!(
            roster_row(&state, community_id, &owner)
                .await
                .expect("owner row")
                .0,
            "owner"
        );

        // Without the header and the field, a transfer behaves as before.
        let mut legacy = body("member");
        legacy
            .as_object_mut()
            .expect("object")
            .remove("previous_owner_role");
        let json = ok(post_as(&state, &operator, TRANSFER, legacy, &[]).await).await;
        assert_eq!(json["status"], "transferred");
        assert_eq!(
            roster_row(&state, community_id, &owner).await,
            Some(("member".to_owned(), None, None))
        );
    }
}

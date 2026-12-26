//! Colmenis addition: `/operator/communities/agent-channel-creation`
//! (COL-450), the per-community setting that decides whether agent keys
//! create channels or propose them as drafts.

mod postgres_tests {
    use super::super::*;

    const PATH: &str = "/operator/communities/agent-channel-creation";
    const ACTOR: &str = "x-colmenis-actor";

    async fn setting_state(operator: &Keys) -> Option<Arc<AppState>> {
        operator_test_state_configured(
            std::slice::from_ref(operator),
            None,
            "redis://127.0.0.1:1",
            |_| {},
        )
        .await
    }

    /// A signed operator POST carrying `actors` as `x-colmenis-actor` values.
    async fn post_as(
        state: &Arc<AppState>,
        operator: &Keys,
        body: Value,
        actors: &[&str],
    ) -> axum::response::Response {
        let body = body.to_string();
        let url = format!("http://{INGRESS_HOST}{PATH}");
        let auth = nip98_auth_header(operator, &url, "POST", Some(body.as_bytes()));
        let mut request = Request::builder()
            .method("POST")
            .uri(PATH)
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
        host: &str,
        value: &str,
    ) -> axum::response::Response {
        post_as(
            state,
            operator,
            body(host, value),
            &[&Uuid::new_v4().to_string()],
        )
        .await
    }

    async fn get(state: &Arc<AppState>, operator: &Keys, host: &str) -> axum::response::Response {
        signed_operator_request(
            state.clone(),
            operator,
            "GET",
            &format!("{PATH}?community_host={host}"),
            None,
        )
        .await
    }

    fn body(host: &str, value: &str) -> Value {
        serde_json::json!({
            "community_host": host,
            "agent_channel_creation": value,
        })
    }

    async fn error(response: axum::response::Response, status: StatusCode, code: &str) {
        assert_eq!(response.status(), status);
        let json = read_json(response).await;
        assert_eq!(json["code"], code, "{json}");
        assert!(json["error"].is_string(), "{json}");
    }

    async fn ok(response: axum::response::Response) -> Value {
        assert_eq!(response.status(), StatusCode::OK);
        read_json(response).await
    }

    async fn community(state: &Arc<AppState>, operator: &Keys, owner: &Keys) -> String {
        let host = format!("agent-channels-{}.example", Uuid::new_v4().simple());
        assert_eq!(
            provision_community(state.clone(), operator, &host, owner)
                .await
                .status(),
            StatusCode::OK
        );
        host
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn the_setting_defaults_to_draft_and_changes_idempotently() {
        let operator = Keys::generate();
        let Some(state) = setting_state(&operator).await else {
            return;
        };
        let host = community(&state, &operator, &Keys::generate()).await;

        let json = ok(get(&state, &operator, &host).await).await;
        assert_eq!(
            json,
            serde_json::json!({"community_host": host, "agent_channel_creation": "draft"})
        );

        let json = ok(post(&state, &operator, &host, "direct").await).await;
        assert_eq!(
            json,
            serde_json::json!({
                "status": "updated",
                "community_host": host,
                "agent_channel_creation": "direct",
                "previous": "draft",
            })
        );
        let json = ok(get(&state, &operator, &host).await).await;
        assert_eq!(json["agent_channel_creation"], "direct");

        let json = ok(post(&state, &operator, &host, "direct").await).await;
        assert_eq!(
            json,
            serde_json::json!({
                "status": "unchanged",
                "community_host": host,
                "agent_channel_creation": "direct",
            })
        );

        let json = ok(post(&state, &operator, &host, "draft").await).await;
        assert_eq!(json["status"], "updated");
        assert_eq!(json["previous"], "direct");
        let json = ok(get(&state, &operator, &host).await).await;
        assert_eq!(json["agent_channel_creation"], "draft");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn the_routes_require_an_operator_an_actor_and_a_valid_body() {
        let operator = Keys::generate();
        let Some(state) = setting_state(&operator).await else {
            return;
        };
        let host = community(&state, &operator, &Keys::generate()).await;
        let actor = Uuid::new_v4().to_string();

        error(
            post(&state, &Keys::generate(), &host, "direct").await,
            StatusCode::FORBIDDEN,
            "not_operator",
        )
        .await;
        error(
            get(&state, &Keys::generate(), &host).await,
            StatusCode::FORBIDDEN,
            "not_operator",
        )
        .await;
        error(
            post_as(&state, &operator, body(&host, "direct"), &[]).await,
            StatusCode::BAD_REQUEST,
            "actor_required",
        )
        .await;
        error(
            post_as(&state, &operator, body(&host, "direct"), &["not-a-uuid"]).await,
            StatusCode::BAD_REQUEST,
            "invalid_actor",
        )
        .await;
        for value in ["Direct", "open", ""] {
            error(
                post_as(&state, &operator, body(&host, value), &[&actor]).await,
                StatusCode::BAD_REQUEST,
                "invalid_request",
            )
            .await;
        }
        let mut extra = body(&host, "direct");
        extra["community_id"] = Uuid::new_v4().to_string().into();
        error(
            post_as(&state, &operator, extra, &[&actor]).await,
            StatusCode::BAD_REQUEST,
            "invalid_request",
        )
        .await;
        // Nothing above changed the setting.
        let json = ok(get(&state, &operator, &host).await).await;
        assert_eq!(json["agent_channel_creation"], "draft");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn unknown_and_archived_communities_are_not_found() {
        let operator = Keys::generate();
        let Some(state) = setting_state(&operator).await else {
            return;
        };
        let missing = format!("missing-{}.example", Uuid::new_v4().simple());
        error(
            post(&state, &operator, &missing, "direct").await,
            StatusCode::NOT_FOUND,
            "community_not_found",
        )
        .await;
        error(
            get(&state, &operator, &missing).await,
            StatusCode::NOT_FOUND,
            "community_not_found",
        )
        .await;

        let owner = Keys::generate();
        let host = community(&state, &operator, &owner).await;
        archive_for_owner_deletion(&state, &host, &owner).await;
        error(
            post(&state, &operator, &host, "direct").await,
            StatusCode::NOT_FOUND,
            "community_not_found",
        )
        .await;
        error(
            get(&state, &operator, &host).await,
            StatusCode::NOT_FOUND,
            "community_not_found",
        )
        .await;
    }
}

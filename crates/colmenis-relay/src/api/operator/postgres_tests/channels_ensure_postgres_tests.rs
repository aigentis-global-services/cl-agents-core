//! Colmenis addition: `/operator/channels/ensure`, the welcome channel BuilderLab
//! keeps for a community's platform agent (COL-451).

mod postgres_tests {
    use super::super::*;

    const ENSURE: &str = "/operator/channels/ensure";
    const ACTOR: &str = "x-colmenis-actor";

    async fn ensure_state(operator: &Keys) -> Option<Arc<AppState>> {
        operator_test_state_configured(
            std::slice::from_ref(operator),
            None,
            "redis://127.0.0.1:1",
            |_| {},
        )
        .await
    }

    async fn post(
        state: &Arc<AppState>,
        operator: &Keys,
        body: Value,
        actor: Option<Uuid>,
    ) -> axum::response::Response {
        let body = body.to_string();
        let url = format!("http://{INGRESS_HOST}{ENSURE}");
        let auth = nip98_auth_header(operator, &url, "POST", Some(body.as_bytes()));
        let mut request = Request::builder()
            .method("POST")
            .uri(ENSURE)
            .header(header::HOST, INGRESS_HOST)
            .header(header::AUTHORIZATION, auth)
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(actor) = actor {
            request = request.header(ACTOR, actor.to_string());
        }
        build_router(state.clone())
            .oneshot(request.body(Body::from(body)).expect("request"))
            .await
            .expect("response")
    }

    async fn community(
        state: &Arc<AppState>,
        operator: &Keys,
        owner: &Keys,
    ) -> (CommunityId, String) {
        let host = format!("channel-ensure-{}.example", Uuid::new_v4().simple());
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

    fn body(host: &str, owner: &Keys, agent: &Keys, person: &Keys) -> Value {
        serde_json::json!({
            "community_host": host,
            "name": "bienvenida",
            "description": "Bienvenida y ayuda",
            "owner_pubkey": owner.public_key().to_hex(),
            "members": [
                {"pubkey": agent.public_key().to_hex(), "role": "bot"},
                {"pubkey": person.public_key().to_hex(), "role": "member"},
            ],
        })
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn ensure_creates_the_channel_once_and_adds_members_idempotently() {
        let operator = Keys::generate();
        let Some(state) = ensure_state(&operator).await else {
            return;
        };
        let owner = Keys::generate();
        let (community, host) = community(&state, &operator, &owner).await;
        let agent = Keys::generate();
        let person = Keys::generate();
        let actor = Uuid::new_v4();

        // The actor is required.
        let response = post(
            &state,
            &operator,
            body(&host, &owner, &agent, &person),
            None,
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        let response = post(
            &state,
            &operator,
            body(&host, &owner, &agent, &person),
            Some(actor),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let first = read_json(response).await;
        assert_eq!(first["status"], "created", "{first}");
        assert_eq!(first["added"], 2, "{first}");
        let channel: Uuid = first["channel_id"]
            .as_str()
            .expect("channel id")
            .parse()
            .expect("uuid");

        let roles = (
            state
                .db
                .get_member_role(community, channel, &owner.public_key().to_bytes())
                .await
                .expect("owner role"),
            state
                .db
                .get_member_role(community, channel, &agent.public_key().to_bytes())
                .await
                .expect("agent role"),
            state
                .db
                .get_member_role(community, channel, &person.public_key().to_bytes())
                .await
                .expect("person role"),
        );
        assert_eq!(roles.0.as_deref(), Some("owner"));
        assert_eq!(roles.1.as_deref(), Some("bot"));
        assert_eq!(roles.2.as_deref(), Some("member"));

        // Again: the same channel, nobody added.
        let response = post(
            &state,
            &operator,
            body(&host, &owner, &agent, &person),
            Some(actor),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let second = read_json(response).await;
        assert_eq!(second["status"], "existing", "{second}");
        assert_eq!(second["channel_id"], first["channel_id"]);
        assert_eq!(second["added"], 0, "{second}");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn ensure_refuses_an_owner_that_does_not_administer_the_community() {
        let operator = Keys::generate();
        let Some(state) = ensure_state(&operator).await else {
            return;
        };
        let owner = Keys::generate();
        let (_, host) = community(&state, &operator, &owner).await;
        let stranger = Keys::generate();
        let response = post(
            &state,
            &operator,
            body(&host, &stranger, &Keys::generate(), &Keys::generate()),
            Some(Uuid::new_v4()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let json = read_json(response).await;
        assert_eq!(json["code"], "owner_not_admin", "{json}");
    }
}

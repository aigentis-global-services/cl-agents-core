//! Colmenis addition: the channel files routes on the community host and the
//! operator routes of the channel knowledge service.

mod postgres_tests {
    use super::super::*;
    use colmenis_core::channel::{ChannelType, ChannelVisibility};

    const CHANGES: &str = "/operator/channel-files/changes";
    const STATE: &str = "/operator/channel-files/state";
    const MEMBERS: &str = "/operator/channel-members";

    /// The HTTP rate limit needs a reachable Redis.
    async fn files_state(operator: &Keys) -> Option<Arc<AppState>> {
        let redis =
            std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".to_owned());
        operator_test_state_configured(std::slice::from_ref(operator), None, &redis, |_| {}).await
    }

    async fn community(
        state: &Arc<AppState>,
        operator: &Keys,
        owner: &Keys,
    ) -> (CommunityId, String) {
        let host = format!("channel-files-{}.example", Uuid::new_v4().simple());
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

    /// A NIP-98 signed request on the community host.
    async fn on_host(
        state: &Arc<AppState>,
        host: &str,
        keys: &Keys,
        method: &str,
        path_and_query: &str,
        body: Option<Value>,
    ) -> axum::response::Response {
        let body = body.map(|body| body.to_string());
        let auth = nip98_auth_header(
            keys,
            &format!("https://{host}{path_and_query}"),
            method,
            body.as_deref().map(str::as_bytes),
        );
        let mut request = Request::builder()
            .method(method)
            .uri(path_and_query)
            .header(header::HOST, host)
            .header(header::AUTHORIZATION, auth);
        if body.is_some() {
            request = request.header(header::CONTENT_TYPE, "application/json");
        }
        build_router(state.clone())
            .oneshot(
                request
                    .body(body.map_or_else(Body::empty, Body::from))
                    .expect("request"),
            )
            .await
            .expect("response")
    }

    async fn status_and_json(response: axum::response::Response) -> (StatusCode, Value) {
        let status = response.status();
        (status, read_json(response).await)
    }

    /// Every feed row of `channel` as `(op, path, from)`.
    async fn feed(
        state: &Arc<AppState>,
        operator: &Keys,
        channel: Uuid,
    ) -> Vec<(String, Value, Value)> {
        let mut seen = Vec::new();
        let mut after = "0".to_owned();
        loop {
            let response = signed_operator_request(
                state.clone(),
                operator,
                "GET",
                &format!("{CHANGES}?after={after}&limit=1000"),
                None,
            )
            .await;
            let (status, json) = status_and_json(response).await;
            assert_eq!(status, StatusCode::OK, "{json}");
            let changes = json["changes"].as_array().expect("changes").clone();
            let next = json["next_cursor"].as_str().expect("cursor").to_owned();
            if changes.is_empty() {
                assert_eq!(next, after, "an empty page keeps the cursor");
                break;
            }
            after = next;
            seen.extend(
                changes
                    .into_iter()
                    .filter(|change| change["channel_id"] == channel.to_string())
                    .map(|change| {
                        (
                            change["op"].as_str().expect("op").to_owned(),
                            change["path"].clone(),
                            change.get("from").cloned().unwrap_or(Value::Null),
                        )
                    }),
            );
        }
        seen
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn members_manage_files_and_the_knowledge_service_follows() {
        let operator = Keys::generate();
        let Some(state) = files_state(&operator).await else {
            return;
        };
        let owner = Keys::generate();
        let (community_id, host) = community(&state, &operator, &owner).await;
        let channel = state
            .db
            .create_channel(
                community_id,
                &format!("files-{}", Uuid::new_v4().simple()),
                ChannelType::Stream,
                ChannelVisibility::Open,
                None,
                &owner.public_key().to_bytes(),
                None,
            )
            .await
            .expect("create channel")
            .id;
        let base = format!("/api/channels/{channel}");

        let (status, json) = status_and_json(
            on_host(
                &state,
                &host,
                &owner,
                "GET",
                &format!("{base}/file-settings"),
                None,
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(
            json,
            serde_json::json!({"files_write": "members", "knowledge": false})
        );

        // Folders, with the contract's errors.
        let folders = format!("{base}/folders");
        let (status, json) = status_and_json(
            on_host(
                &state,
                &host,
                &owner,
                "POST",
                &folders,
                Some(serde_json::json!({"path": "/docs"})),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{json}");
        assert_eq!(json["folder"], true);
        assert_eq!(json["path"], "/docs");
        assert_eq!(json["uploaded_by"], owner.public_key().to_hex());
        for (path, status, code) in [
            ("/docs", StatusCode::CONFLICT, "path_exists"),
            ("docs", StatusCode::UNPROCESSABLE_ENTITY, "invalid_path"),
            ("/a/../b", StatusCode::UNPROCESSABLE_ENTITY, "invalid_path"),
        ] {
            let (got, json) = status_and_json(
                on_host(
                    &state,
                    &host,
                    &owner,
                    "POST",
                    &folders,
                    Some(serde_json::json!({"path": path})),
                )
                .await,
            )
            .await;
            assert_eq!(
                (got, json["error"].as_str()),
                (status, Some(code)),
                "{path}"
            );
        }
        let unknown = format!("/api/channels/{}/files", Uuid::new_v4());
        let (status, json) =
            status_and_json(on_host(&state, &host, &owner, "GET", &unknown, None).await).await;
        assert_eq!(
            (status, json["error"].as_str()),
            (StatusCode::NOT_FOUND, Some("not_found"))
        );

        // A file recorded through the store (its blob lives in object storage).
        let sha256 = "ab".repeat(32);
        sqlx::query(
            "INSERT INTO media_uploaders (community_id, sha256, pubkey) VALUES ($1, $2, $3)",
        )
        .bind(community_id.as_uuid())
        .bind(&sha256)
        .bind(owner.public_key().to_bytes().as_slice())
        .execute(state.db.pool())
        .await
        .expect("record uploader");
        state
            .db
            .put_channel_file(
                community_id,
                channel,
                colmenis_db::channel_files::FileActor {
                    pubkey: &owner.public_key().to_bytes(),
                    agent: false,
                },
                colmenis_db::channel_files::NewFile {
                    path: "/docs/a.pdf",
                    name: "a.pdf",
                    sha256: &sha256,
                    size: 3,
                    mime: "application/pdf",
                },
                colmenis_db::channel_files::FileLimits {
                    max_file_bytes: 1 << 20,
                    max_channel_bytes: 1 << 30,
                },
            )
            .await
            .expect("put file")
            .expect("allowed");

        let (status, json) = status_and_json(
            on_host(
                &state,
                &host,
                &owner,
                "GET",
                &format!("{base}/files?prefix=/docs&limit=1"),
                None,
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["files"][0]["path"], "/docs");
        assert_eq!(json["next_cursor"], "/docs");
        let (status, json) = status_and_json(
            on_host(
                &state,
                &host,
                &owner,
                "GET",
                &format!("{base}/files?prefix=/docs&cursor=/docs"),
                None,
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["files"][0]["path"], "/docs/a.pdf");
        assert_eq!(json["files"][0]["index_state"], "off");
        assert_eq!(json["next_cursor"], Value::Null);

        // Knowledge on, a move, and the feed.
        let (status, json) = status_and_json(
            on_host(
                &state,
                &host,
                &owner,
                "PATCH",
                &format!("{base}/file-settings"),
                Some(serde_json::json!({"knowledge": true})),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["knowledge"], true);
        let (status, json) = status_and_json(
            on_host(
                &state,
                &host,
                &owner,
                "POST",
                &format!("{base}/files/move"),
                Some(serde_json::json!({"from": "/docs", "to": "/papers"})),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["moved"], 2);
        assert_eq!(
            feed(&state, &operator, channel).await,
            vec![
                ("knowledge_on".to_owned(), Value::Null, Value::Null),
                ("upsert".to_owned(), "/docs/a.pdf".into(), Value::Null),
                (
                    "move".to_owned(),
                    "/papers/a.pdf".into(),
                    "/docs/a.pdf".into()
                ),
            ]
        );

        // The knowledge service reports states; a stale blob is ignored.
        for (sha, updated) in [(sha256.clone(), true), ("cd".repeat(32), false)] {
            let body = serde_json::json!({
                "channel_id": channel,
                "path": "/papers/a.pdf",
                "sha256": sha,
                "state": "indexed",
            });
            let (status, json) = status_and_json(
                signed_operator_request(
                    state.clone(),
                    &operator,
                    "POST",
                    STATE,
                    Some(body.to_string()),
                )
                .await,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{json}");
            assert_eq!(json["updated"], updated);
        }
        let bad = serde_json::json!({
            "channel_id": channel, "path": "/papers/a.pdf", "sha256": sha256, "state": "off",
        });
        let (status, json) = status_and_json(
            signed_operator_request(
                state.clone(),
                &operator,
                "POST",
                STATE,
                Some(bad.to_string()),
            )
            .await,
        )
        .await;
        assert_eq!(
            (status, json["code"].as_str()),
            (StatusCode::BAD_REQUEST, Some("invalid_request"))
        );

        let (status, json) = status_and_json(
            signed_operator_request(
                state.clone(),
                &operator,
                "GET",
                &format!("{MEMBERS}?channel_id={channel}"),
                None,
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["knowledge"], true);
        assert_eq!(json["community_id"], community_id.as_uuid().to_string());
        assert_eq!(
            json["members"],
            serde_json::json!([{"pubkey": owner.public_key().to_hex(), "role": "owner"}])
        );
        let (status, json) = status_and_json(
            signed_operator_request(
                state.clone(),
                &operator,
                "GET",
                &format!("{MEMBERS}?channel_id={}", Uuid::new_v4()),
                None,
            )
            .await,
        )
        .await;
        assert_eq!(
            (status, json["code"].as_str()),
            (StatusCode::NOT_FOUND, Some("channel_not_found"))
        );
        let (status, json) = status_and_json(
            signed_operator_request(state.clone(), &Keys::generate(), "GET", CHANGES, None).await,
        )
        .await;
        assert_eq!(
            (status, json["code"].as_str()),
            (StatusCode::FORBIDDEN, Some("not_operator"))
        );

        // The listing shows the reported state; deleting the folder removes both.
        let (status, json) = status_and_json(
            on_host(&state, &host, &owner, "GET", &format!("{base}/files"), None).await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["files"][1]["path"], "/papers/a.pdf");
        assert_eq!(json["files"][1]["index_state"], "indexed");
        let (status, json) = status_and_json(
            on_host(
                &state,
                &host,
                &owner,
                "DELETE",
                &format!("{base}/files?path=/papers"),
                None,
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["deleted"], 2);
        let (status, json) = status_and_json(
            on_host(
                &state,
                &host,
                &owner,
                "GET",
                &format!("{base}/files/download?path=/papers/a.pdf"),
                None,
            )
            .await,
        )
        .await;
        assert_eq!(
            (status, json["error"].as_str()),
            (StatusCode::NOT_FOUND, Some("not_found"))
        );
        assert_eq!(
            feed(&state, &operator, channel).await.last(),
            Some(&("delete".to_owned(), "/papers/a.pdf".into(), Value::Null))
        );
    }
}

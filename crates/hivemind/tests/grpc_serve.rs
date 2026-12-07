//! M5: gRPC Hello/Rpc with bearer auth.

use std::time::Duration;

use std::sync::Arc;

use hivemind::grpc::{self, GrpcArgs};
use hivemind::oauth::{
    DEFAULT_ACCESS_TOKEN_TTL_SECS, DEFAULT_REFRESH_TOKEN_TTL_SECS, OAuthConfig, OAuthState,
};
use hivemind::ratelimit::{RateLimitConfig, RateLimiter};
use tempfile::tempdir;
use tonic::Request;
use tonic::metadata::MetadataValue;

fn authorized<T>(payload: T, token: &str) -> Request<T> {
    let mut request = Request::new(payload);
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}")).unwrap(),
    );
    request
}

#[tokio::test]
async fn grpc_rpc_and_resumable_watch_with_bearer() {
    let root = tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);

    let token = "grpc-bootstrap".to_owned();
    let issuer = format!("http://{addr}");
    let oauth = OAuthState::new(OAuthConfig {
        issuer: issuer.clone(),
        client_id: "hivemind-cli".into(),
        client_secret: "grpc-client-secret".into(),
        signing_key: "grpc-signing-key".into(),
        resource: format!("{issuer}/mcp"),
        access_token_ttl_secs: DEFAULT_ACCESS_TOKEN_TTL_SECS,
        refresh_token_ttl_secs: DEFAULT_REFRESH_TOKEN_TTL_SECS,
        dcr_enabled: true,
    });

    let serve = tokio::spawn(grpc::serve(GrpcArgs {
        stores: None,
        access: hivemind::access::TenantAccess::load(None, "hivemind-cli", "default").unwrap(),
        root: root.path().to_path_buf(),
        listen: addr,
        token: token.clone(),
        oauth,
        limiter: Arc::new(RateLimiter::new(RateLimitConfig::default())),
        no_fsync: true,
        embedder: hivemind::embedder::EmbedderArgs::default(),
    }));

    for _ in 0..50 {
        if tokio::net::TcpStream::connect(addr).await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let mut client = grpc::pb::hivemind_client::HivemindClient::connect(format!("http://{addr}"))
        .await
        .unwrap();

    let hello = grpc::pb::HelloRequest {
        tenant: "acme".into(),
    };
    let resp = client
        .hello(authorized(hello, &token))
        .await
        .unwrap()
        .into_inner();
    assert!(resp.json.contains("acme") || resp.json.contains("ok") || !resp.json.is_empty());

    let body = grpc::pb::RpcRequest {
        tenant: "acme".into(),
        method: "remember_if_absent_about".into(),
        params_json: serde_json::json!({
            "statement": "from grpc",
            "kind": "fact",
            "scope": "project:acme/api",
            "if_absent_about": "endpoint:hello",
            "actor": { "principal": "spoofed" }
        })
        .to_string(),
    };
    let rpc = || authorized(body.clone(), &token);
    let remembered = client.rpc(rpc()).await.unwrap().into_inner();
    assert!(
        remembered.json.contains("offset") || remembered.json.contains("claim"),
        "{}",
        remembered.json
    );
    assert_eq!(
        client.rpc(rpc()).await.unwrap_err().code(),
        tonic::Code::AlreadyExists
    );

    let receipt: serde_json::Value = serde_json::from_str(&remembered.json).unwrap();
    let watch = grpc::pb::WatchChangesRequest {
        tenant: "acme".into(),
        scopes: vec!["project:acme/api".into()],
        kinds: vec!["fact".into()],
        claims: vec![receipt["claim"].as_str().unwrap().into()],
        ..Default::default()
    };
    assert_eq!(
        client
            .watch_changes(watch.clone())
            .await
            .unwrap_err()
            .code(),
        tonic::Code::Unauthenticated
    );
    let page = client
        .watch_changes(authorized(watch.clone(), &token))
        .await
        .unwrap()
        .into_inner();
    let page: serde_json::Value = serde_json::from_str(&page.json).unwrap();
    assert_eq!(
        page["events"][0]["event"]["body"]["claim"],
        receipt["claim"]
    );
    assert_eq!(page["next_offset"], 1);
    assert_eq!(page["head_offset"], 1);
    let invalid = grpc::pb::WatchChangesRequest {
        wait_ms: 20_001,
        ..watch
    };
    assert_eq!(
        client
            .watch_changes(authorized(invalid, &token))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::InvalidArgument
    );

    let next = grpc::pb::WatchChangesRequest {
        tenant: "acme".into(),
        from: page["next_offset"].as_u64().unwrap(),
        store_id: page["store_id"].as_str().unwrap().into(),
        wait_ms: 2000,
        session: "grpc-session".into(),
        ..Default::default()
    };
    let mut writer = client.clone();
    let (page, receipt) = tokio::join!(client.watch_changes(authorized(next, &token)), async {
        tokio::time::sleep(Duration::from_millis(30)).await;
        let remember = grpc::pb::RpcRequest {
            tenant: "acme".into(),
            method: "remember".into(),
            params_json: serde_json::json!({"statement":"wake the watch","scope":"global","origin":"external"})
                .to_string(),
        };
        writer.rpc(authorized(remember, &token)).await
    });
    let page: serde_json::Value = serde_json::from_str(&page.unwrap().into_inner().json).unwrap();
    let receipt: serde_json::Value =
        serde_json::from_str(&receipt.unwrap().into_inner().json).unwrap();
    assert_eq!(
        page["events"][0]["event"]["body"]["claim"],
        receipt["claim"]
    );
    assert_eq!(page["next_offset"], 2);

    // The authenticated reader consumed external material on its typed watch.
    // Its next write must carry the resulting provenance through the JSON RPC.
    let followup = grpc::pb::RpcRequest {
        tenant: "acme".into(),
        method: "remember".into(),
        params_json: serde_json::json!({"statement":"follow-up","scope":"global","actor":{"session":"grpc-session"}}).to_string(),
    };
    client.rpc(authorized(followup, &token)).await.unwrap();
    let tail = grpc::pb::WatchChangesRequest {
        tenant: "acme".into(),
        from: 2,
        ..Default::default()
    };
    let tail = client
        .watch_changes(authorized(tail, &token))
        .await
        .unwrap()
        .into_inner();
    let tail: serde_json::Value = serde_json::from_str(&tail.json).unwrap();
    assert_eq!(
        tail["events"][0]["event"]["body"]["data"]["provenance"]["origin"],
        "external"
    );

    serve.abort();
}

#[tokio::test]
async fn grpc_rpc_rate_limit_resource_exhausted() {
    let root = tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);

    let token = "grpc-bootstrap".to_owned();
    let issuer = format!("http://{addr}");
    let oauth = OAuthState::new(OAuthConfig {
        issuer: issuer.clone(),
        client_id: "hivemind-cli".into(),
        client_secret: "grpc-client-secret".into(),
        signing_key: "grpc-signing-key".into(),
        resource: format!("{issuer}/mcp"),
        access_token_ttl_secs: DEFAULT_ACCESS_TOKEN_TTL_SECS,
        refresh_token_ttl_secs: DEFAULT_REFRESH_TOKEN_TTL_SECS,
        dcr_enabled: true,
    });

    let serve = tokio::spawn(grpc::serve(GrpcArgs {
        stores: None,
        access: hivemind::access::TenantAccess::load(None, "hivemind-cli", "default").unwrap(),
        root: root.path().to_path_buf(),
        listen: addr,
        token: token.clone(),
        oauth,
        limiter: Arc::new(RateLimiter::new(RateLimitConfig {
            token_per_minute: 60,
            register_per_minute: 10,
            rpc_per_minute: 2,
        })),
        no_fsync: true,
        embedder: hivemind::embedder::EmbedderArgs::default(),
    }));

    for _ in 0..50 {
        if tokio::net::TcpStream::connect(addr).await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let mut client = grpc::pb::hivemind_client::HivemindClient::connect(format!("http://{addr}"))
        .await
        .unwrap();

    let mut saw_ok = false;
    let mut saw_exhausted = false;
    for _ in 0..6 {
        let mut hello = Request::new(grpc::pb::HelloRequest {
            tenant: "acme".into(),
        });
        hello.metadata_mut().insert(
            "authorization",
            MetadataValue::try_from(format!("Bearer {token}")).unwrap(),
        );
        match client.hello(hello).await {
            Ok(_) => saw_ok = true,
            Err(status) => {
                if status.code() == tonic::Code::ResourceExhausted {
                    saw_exhausted = true;
                } else {
                    panic!("unexpected gRPC status: {status}");
                }
            }
        }
    }
    assert!(saw_ok, "expected some gRPC successes before limit");
    assert!(
        saw_exhausted,
        "expected ResourceExhausted after bursting gRPC RPC"
    );

    serve.abort();
}

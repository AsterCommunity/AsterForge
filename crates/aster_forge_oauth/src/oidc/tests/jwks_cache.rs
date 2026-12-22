use super::*;

#[tokio::test]
async fn jwks_cache_is_scoped_by_client_id() {
    let key = SignatureTestKey::generate(SignatureAlgorithm::Es256).unwrap();
    let server = start_server(vec![jwks(&[jwk(&key, "key")])]).await;
    let http = HttpClient::builder().no_proxy().build().unwrap();
    let clock = ManualClock::new(chrono::DateTime::from_timestamp(NOW, 0).unwrap());
    let runtime = Arc::new(OidcRuntime::new(Arc::new(clock)));
    let client = |client_id: &str| {
        OidcClient::exact(
            OidcClientSettings {
                issuer: server.issuer.clone(),
                client_id: client_id.to_owned(),
                client_secret: None,
                authentication_method: ClientAuthenticationMethod::PublicClient,
                scopes: "openid".to_owned(),
            },
            http.clone(),
            Arc::clone(&runtime),
        )
        .unwrap()
    };
    let first = client("client-a");
    let second = client("client-b");
    let first_metadata = first.discover().await.unwrap();
    let second_metadata = second.discover().await.unwrap();

    assert_eq!(first.jwks_key_count(&first_metadata).await.unwrap(), 1);
    assert_eq!(second.jwks_key_count(&second_metadata).await.unwrap(), 1);
    assert_eq!(server.jwks_requests.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn concurrent_jwks_reads_share_one_fetch() {
    let key = SignatureTestKey::generate(SignatureAlgorithm::Es256).unwrap();
    let server = start_server_with(
        vec![jwks(&[jwk(&key, "key")])],
        ServerPolicy {
            jwks_delay: Duration::from_millis(100),
            cache_control: Some("max-age=60"),
        },
    )
    .await;
    let http = HttpClient::builder().no_proxy().build().unwrap();
    let clock = ManualClock::new(chrono::DateTime::from_timestamp(NOW, 0).unwrap());
    let runtime = Arc::new(OidcRuntime::new(Arc::new(clock)));
    let client = OidcClient::exact(
        OidcClientSettings {
            issuer: server.issuer.clone(),
            client_id: CLIENT_ID.to_owned(),
            client_secret: None,
            authentication_method: ClientAuthenticationMethod::PublicClient,
            scopes: "openid".to_owned(),
        },
        http,
        runtime,
    )
    .unwrap();
    let metadata = client.discover().await.unwrap();

    let (first, second) = tokio::join!(
        client.jwks_key_count(&metadata),
        client.jwks_key_count(&metadata)
    );
    assert_eq!(first.unwrap(), 1);
    assert_eq!(second.unwrap(), 1);
    assert_eq!(server.jwks_requests.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn cancelled_jwks_fetch_does_not_poison_the_next_request() {
    let key = SignatureTestKey::generate(SignatureAlgorithm::Es256).unwrap();
    let server = start_server_with(
        vec![jwks(&[jwk(&key, "key")])],
        ServerPolicy {
            jwks_delay: Duration::from_millis(150),
            cache_control: None,
        },
    )
    .await;
    let http = HttpClient::builder().no_proxy().build().unwrap();
    let clock = ManualClock::new(chrono::DateTime::from_timestamp(NOW, 0).unwrap());
    let runtime = Arc::new(OidcRuntime::new(Arc::new(clock)));
    let client = Arc::new(
        OidcClient::exact(
            OidcClientSettings {
                issuer: server.issuer.clone(),
                client_id: CLIENT_ID.to_owned(),
                client_secret: None,
                authentication_method: ClientAuthenticationMethod::PublicClient,
                scopes: "openid".to_owned(),
            },
            http,
            runtime,
        )
        .unwrap(),
    );
    let metadata = client.discover().await.unwrap();
    let first_client = Arc::clone(&client);
    let first_metadata = metadata.clone();
    let first = tokio::spawn(async move { first_client.jwks_key_count(&first_metadata).await });
    for _ in 0..100 {
        if server.jwks_requests.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(server.jwks_requests.load(Ordering::SeqCst), 1);
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());

    assert_eq!(client.jwks_key_count(&metadata).await.unwrap(), 1);
    assert_eq!(server.jwks_requests.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn cache_control_controls_jwks_reuse() {
    for (cache_control, expected_requests) in [("max-age=60", 1), ("no-store", 2)] {
        let key = SignatureTestKey::generate(SignatureAlgorithm::Es256).unwrap();
        let server = start_server_with(
            vec![jwks(&[jwk(&key, "key")])],
            ServerPolicy {
                jwks_delay: Duration::ZERO,
                cache_control: Some(cache_control),
            },
        )
        .await;
        let http = HttpClient::builder().no_proxy().build().unwrap();
        let clock = ManualClock::new(chrono::DateTime::from_timestamp(NOW, 0).unwrap());
        let runtime = Arc::new(OidcRuntime::new(Arc::new(clock)));
        let client = OidcClient::exact(
            OidcClientSettings {
                issuer: server.issuer.clone(),
                client_id: CLIENT_ID.to_owned(),
                client_secret: None,
                authentication_method: ClientAuthenticationMethod::PublicClient,
                scopes: "openid".to_owned(),
            },
            http,
            runtime,
        )
        .unwrap();
        let metadata = client.discover().await.unwrap();
        assert_eq!(client.jwks_key_count(&metadata).await.unwrap(), 1);
        assert_eq!(client.jwks_key_count(&metadata).await.unwrap(), 1);
        assert_eq!(
            server.jwks_requests.load(Ordering::SeqCst),
            expected_requests,
            "{cache_control}"
        );
    }
}

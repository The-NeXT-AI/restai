use super::*;
use crate::{MapSecrets, SecretProvider};
use std::collections::HashMap;
async fn store() -> Arc<Store> {
    let s = S3Config {
        endpoint: "https://s3.example.test".into(),
        bucket: "private-media".into(),
        access_key_id_secret: "s3_id".into(),
        secret_access_key_secret: "s3_key".into(),
        ..Default::default()
    };
    let c = crate::config::Config {
        media_storage: Some(Arc::new(s.clone())),
        ..Default::default()
    };
    let secrets = MapSecrets(HashMap::from([
        ("s3_id".into(), "TESTACCESSKEY".into()),
        ("s3_key".into(), "synthetic-private-test-key".into()),
    ]));
    let resolved = ResolvedSecrets::load(&c, &secrets as &dyn SecretProvider)
        .await
        .unwrap();
    Store::prepare(&s, &resolved, None, &c).unwrap()
}
#[tokio::test]
async fn audio_reference_is_tenant_bound_expiring_authenticated_and_safe_to_display() {
    let s = store().await;
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1700000000);
    let input =
        serde_json::json!({"content_type":"audio/wav","content_length":4,"filename":"sample.wav"});
    let issued = s.issue_audio_at(input, Some(42), now).unwrap();
    let token = issued["object"].as_str().unwrap();
    let r = s.audio_reference_at(token, Some(42), now).unwrap();
    assert!(r.key.starts_with("restai/tenant-42/audio/"));
    assert_eq!(r.content_length, 4);
    assert!(s.audio_reference_at(token, Some(43), now).is_err());
    assert!(s.audio_reference_at(token, None, now).is_err());
    assert!(
        s.audio_reference_at(
            token,
            Some(42),
            now + Duration::from_secs(s.config.reference_ttl_secs)
        )
        .is_err()
    );
    let mut tampered = token.as_bytes().to_vec();
    tampered[5] = if tampered[5] == b'A' { b'B' } else { b'A' };
    assert!(
        s.audio_reference_at(std::str::from_utf8(&tampered).unwrap(), Some(42), now)
            .is_err()
    );
    assert!(!issued.to_string().contains("synthetic-private-test-key"));
    assert!(!format!("{:?}", s.config).contains("synthetic-private-test-key"));
}
#[tokio::test]
async fn unsafe_audio_fields_and_key_traversal_are_not_signed() {
    let s = store().await;
    for v in [
        serde_json::json!({"content_type":"text/plain","content_length":4}),
        serde_json::json!({"content_type":"audio/wav","content_length":0}),
        serde_json::json!({"content_type":"audio/wav","content_length":4,"filename":"../file.wav"}),
        serde_json::json!({"content_type":"audio/wav","content_length":4,"key":"other-tenant/key"}),
    ] {
        assert!(s.issue_audio(v, None).is_err());
    }
    for key in ["", "/key", "../key", "a/../key", "a//key"] {
        assert!(s.object_url(key).is_err());
    }
    assert_eq!(
        s.object_url("a b/世界%+.wav").unwrap().path(),
        "/private-media/a%20b/%E4%B8%96%E7%95%8C%25%2B.wav"
    );
}
#[tokio::test]
async fn virtual_host_and_region_are_explicit() {
    let old = store().await;
    let mut config = old.config.clone();
    config.path_style = false;
    config.region = "auto".into();
    let c = crate::config::Config::default();
    let secrets = MapSecrets(HashMap::from([
        ("s3_id".into(), "TESTACCESSKEY".into()),
        ("s3_key".into(), "synthetic-private-test-key".into()),
    ]));
    let source = crate::config::Config {
        media_storage: Some(Arc::new(config.clone())),
        ..Default::default()
    };
    let secrets = ResolvedSecrets::load(&source, &secrets).await.unwrap();
    let s = Store::prepare(&config, &secrets, None, &c).unwrap();
    assert_eq!(
        s.object_url("prefix/file").unwrap().as_str(),
        "https://private-media.s3.example.test/prefix/file"
    );
    let url = s.download("prefix/file", 4, "video/mp4").unwrap();
    assert!(
        url["download_url"]
            .as_str()
            .unwrap()
            .contains("%2Fauto%2Fs3%2Faws4_request")
    );
}

#[tokio::test]
async fn public_links_use_the_explicit_public_s3_host_without_rewriting_internal_io() {
    let old = store().await;
    let mut config = old.config.clone();
    config.public_endpoint = Some("https://public-s3.example.test".into());
    let c = crate::config::Config {
        media_storage: Some(Arc::new(config.clone())),
        ..Default::default()
    };
    let secrets = MapSecrets(HashMap::from([
        ("s3_id".into(), "TESTACCESSKEY".into()),
        ("s3_key".into(), "synthetic-private-test-key".into()),
    ]));
    let resolved = ResolvedSecrets::load(&c, &secrets).await.unwrap();
    let s = Store::prepare(&config, &resolved, None, &c).unwrap();
    assert_eq!(
        s.object_url("prefix/key").unwrap().host_str(),
        Some("s3.example.test")
    );
    let uploaded = s
        .issue_audio(
            serde_json::json!({"content_type":"audio/wav","content_length":4}),
            None,
        )
        .unwrap();
    assert_eq!(
        Url::parse(uploaded["upload"]["url"].as_str().unwrap())
            .unwrap()
            .host_str(),
        Some("public-s3.example.test")
    );
    let downloaded = s.download("prefix/key", 4, "video/mp4").unwrap();
    assert_eq!(
        Url::parse(downloaded["download_url"].as_str().unwrap())
            .unwrap()
            .host_str(),
        Some("public-s3.example.test")
    );
}

#[tokio::test]
async fn audio_reference_survives_identical_reload_but_not_a_principal_change() {
    let old = store().await;
    let c = crate::config::Config {
        media_storage: Some(Arc::new(old.config.clone())),
        ..Default::default()
    };
    let mut source = MapSecrets(HashMap::from([
        ("s3_id".into(), "TESTACCESSKEY".into()),
        ("s3_key".into(), "synthetic-private-test-key".into()),
    ]));
    let secrets = ResolvedSecrets::load(&c, &source).await.unwrap();
    let reloaded = Store::prepare(&old.config, &secrets, Some(&old), &c).unwrap();
    assert!(Arc::ptr_eq(&old, &reloaded));
    let issued = old
        .issue_audio(
            serde_json::json!({"content_type":"audio/wav","content_length":4}),
            Some(42),
        )
        .unwrap();
    let token = issued["object"].as_str().unwrap();
    assert!(reloaded.audio_reference(token, Some(42)).is_ok());
    source.0.insert("s3_id".into(), "OTHERACCESSKEY".into());
    let secrets = ResolvedSecrets::load(&c, &source).await.unwrap();
    let changed = Store::prepare(&old.config, &secrets, Some(&old), &c).unwrap();
    assert!(!Arc::ptr_eq(&old, &changed));
    assert!(changed.audio_reference(token, Some(42)).is_err());
}

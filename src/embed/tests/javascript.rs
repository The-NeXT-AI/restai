#![cfg(feature = "javascript")]
mod support;
use restai_embed::*;
use std::{
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};
use support::*;
struct Directory(PathBuf);
impl Directory {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "restai-embed-js-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
#[tokio::test]
async fn javascript_requires_explicit_base_dir_and_reports_unobservable_cleanup() {
    let mut c = config("http://127.0.0.1:9/unused");
    c.javascript = vec![javascript::ScriptConfig {
        name: "script".into(),
        path: "script.js".into(),
        filter: true,
        ..Default::default()
    }];
    let result = EmbeddedGateway::builder(c)
        .registry(registry())
        .auth(AuthPolicy::HostManaged)
        .build()
        .await;
    assert!(matches!(result,Err(Error::Config(message)) if message.contains("base_dir")));
    let g = gateway(config("http://127.0.0.1:9/unused")).await;
    let report = g.control().shutdown(Duration::ZERO).await;
    assert!(report.status.native_idle());
    assert!(report.status.javascript_cleanup_untracked);
    assert!(!report.fully_drained);
}
#[tokio::test]
async fn sdk_file_scripts_reload_atomically_without_losing_native_protocols() {
    let directory = Directory::new();
    let path = directory.0.join("script.js");
    std::fs::write(
        &path,
        "export const hooks={on_response(value){value.text='first';return value;}};",
    )
    .unwrap();
    let server = reply_server().await;
    let mut c = config(&server.url);
    c.javascript = vec![javascript::ScriptConfig {
        name: "script".into(),
        path: "script.js".into(),
        filter: true,
        ..Default::default()
    }];
    c.routes[0].filters = vec!["script".into()];
    let g = EmbeddedGateway::builder(c.clone())
        .registry(registry())
        .auth(AuthPolicy::HostManaged)
        .base_dir(&directory.0)
        .build()
        .await
        .unwrap();
    assert!(text(g.handle(request(false)).await).await.contains("first"));
    std::fs::write(
        &path,
        "export const hooks={on_response(value){value.text='second';return value;}};",
    )
    .unwrap();
    g.control().reload(c.clone()).await.unwrap();
    assert!(g.control().has_protocol("private"));
    assert!(
        text(g.handle(request(false)).await)
            .await
            .contains("second")
    );
    std::fs::write(
        &path,
        "throw new Error('invalid candidate');export const hooks={};",
    )
    .unwrap();
    assert!(g.control().reload(c).await.is_err());
    assert_eq!(g.control().status().generation, 2);
    assert!(
        text(g.handle(request(false)).await)
            .await
            .contains("second")
    );
}

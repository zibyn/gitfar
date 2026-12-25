use std::io::Write;
use std::process::Command;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::Request;
use gitfar_proto::ErrorCode;
use gitfard::cache::RepoCache;
use gitfard::config::ConfigHandle;
use http_body_util::BodyExt;
use tower::ServiceExt;

// sha256("gfr_good")
const HEX: &str = "d8ad68507997592ff320792b0431158f1063b40b9bd0d87d8f668c6b7c49281f";

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Captured {
    fn install(&self) -> tracing::subscriber::DefaultGuard {
        let w = self.clone();
        let sub = tracing_subscriber::fmt()
            .json()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || w.clone())
            .finish();
        tracing::subscriber::set_default(sub)
    }
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

fn config(dir: &std::path::Path, tokens: &str) -> String {
    let cache_dir = dir.join("cache").display().to_string();
    format!("[server]\nlisten = \"127.0.0.1:0\"\ncache_dir = \"{cache_dir}\"\n[cache]\ndisk_budget = \"1GB\"\ndisk_min_free = \"0B\"\n{tokens}")
}

#[tokio::test]
async fn logs_never_contain_token_or_hash() {
    let logs = Captured::default();
    let _g = logs.install();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gitfard.toml");
    let tokens = format!("[[client_tokens]]\nid = \"ci-bot\"\nhash = \"sha256:{HEX}\"\nexpires_at = \"2020-01-01T00:00:00Z\"\n");
    std::fs::write(&path, config(dir.path(), &tokens)).unwrap();
    let h = Arc::new(ConfigHandle::load(&path).unwrap());
    let cache = Arc::new(RepoCache::open(h.clone()).unwrap());
    for auth in ["Bearer gfr_good", "Bearer gfr_wrong"] {
        let req = Request::get("/v1/whoami").header("authorization", auth);
        gitfard::http::router(h.clone(), cache.clone())
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
    }
    let text = logs.text();
    assert!(text.contains(r#""token":"none""#), "{text}");
    for secret in ["gfr_", HEX, &HEX[..8]] {
        assert!(!text.contains(secret), "{secret} leaked: {text}");
    }
}

#[test]
fn zero_tokens_warns_on_load_and_reload() {
    let logs = Captured::default();
    let _g = logs.install();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gitfard.toml");
    std::fs::write(&path, config(dir.path(), "")).unwrap();
    let h = ConfigHandle::load(&path).unwrap();
    // Startup: main calls this once logging is initialised.
    h.current().warn_if_no_client_tokens();
    assert_eq!(
        logs.text().matches("no client_tokens").count(),
        1,
        "{}",
        logs.text()
    );
    h.reload().unwrap();
    assert_eq!(
        logs.text().matches("no client_tokens").count(),
        2,
        "{}",
        logs.text()
    );
    assert!(logs.text().contains(r#""level":"WARN""#));
}

#[test]
fn no_warning_when_tokens_exist() {
    let logs = Captured::default();
    let _g = logs.install();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gitfard.toml");
    let tokens = format!("[[client_tokens]]\nid = \"ci-bot\"\nhash = \"sha256:{HEX}\"\n");
    std::fs::write(&path, config(dir.path(), &tokens)).unwrap();
    let h = ConfigHandle::load(&path).unwrap();
    h.current().warn_if_no_client_tokens();
    h.reload().unwrap();
    assert!(!logs.text().contains("no client_tokens"), "{}", logs.text());
}

#[tokio::test]
async fn logs_and_metrics_never_contain_repository_credentials() {
    let logs = Captured::default();
    let _g = logs.install();
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let git = |args: &[&str]| {
        let o = Command::new("git")
            .current_dir(&work)
            .args(args)
            .env("LC_ALL", "C")
            .output()
            .unwrap();
        assert!(o.status.success(), "git {args:?}");
    };
    git(&["init", "-q", "-b", "trunk"]);
    std::fs::write(work.join("a.txt"), "hi\n").unwrap();
    git(&["add", "-A"]);
    git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qm",
        "init",
    ]);
    let up = dir.path().join("up/example.com/acme/x.git");
    git(&["clone", "-q", "--bare", ".", up.to_str().unwrap()]);

    // Passes clone through; makes fetch fail the way a rejected credential does, with a
    // GIT_TRACE_CURL line echoing the header git was given.
    let wrapper = dir.path().join("trace-git");
    std::fs::write(
        &wrapper,
        r#"#!/bin/sh
case " $* " in *" fetch "*)
  echo "12:00:00.000000 http.c:756          => Send header: $GIT_CONFIG_VALUE_0" >&2
  echo "fatal: Authentication failed for 'https://example.com/'" >&2
  exit 128;;
esac
exec git "$@"
"#,
    )
    .unwrap();
    Command::new("chmod")
        .arg("+x")
        .arg(&wrapper)
        .status()
        .unwrap();

    let cache_dir = dir.path().join("cache").display().to_string();
    let path = dir.path().join("gitfard.toml");
    let write = |ttl: &str| {
        std::fs::write(
            &path,
            format!(
                "allowlist = [\"example.com/acme\"]\n\
                 [[credentials]]\nprefix = \"example.com/acme\"\ntoken = \"s3cr3t-token\"\n\
                 [server]\nlisten = \"127.0.0.1:0\"\ncache_dir = \"{cache_dir}\"\n\
                 [cache]\ndisk_budget = \"1GB\"\ndisk_min_free = \"0B\"\nbranch_ttl = \"{ttl}\"\n"
            ),
        )
        .unwrap();
    };
    write("3600s");
    let h = Arc::new(ConfigHandle::load(&path).unwrap());
    let base = format!("file://{}/up/", dir.path().display());
    let cache = Arc::new(
        RepoCache::open(h.clone())
            .unwrap()
            .with_upstream(&base, &wrapper),
    );
    let url = "example.com/acme/x";
    let cred = h.current().credentials[0].clone();
    cache
        .ensure(url, Some(&cred), std::time::Duration::from_secs(20))
        .await
        .unwrap();

    write("0s");
    h.reload().unwrap();
    let err = cache
        .ensure(url, Some(&cred), std::time::Duration::from_secs(20))
        .await
        .unwrap_err();
    assert_eq!(err.error.code, ErrorCode::UpstreamUnavailable);

    let req = Request::get("/metrics").body(Body::empty()).unwrap();
    let resp = gitfard::admin::router(h.clone(), cache.clone())
        .oneshot(req)
        .await
        .unwrap();
    let metrics = String::from_utf8(
        resp.into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();

    let text = logs.text();
    assert!(text.contains("fetch failed"), "{text}");
    for secret in [
        "s3cr3t-token",
        "Authorization: Basic",
        "eC1hY2Nlc3MtdG9rZW46czNjcjN0LXRva2Vu",
    ] {
        assert!(!text.contains(secret), "{secret} leaked to logs: {text}");
        assert!(
            !metrics.contains(secret),
            "{secret} leaked to metrics: {metrics}"
        );
    }
}

#![cfg(unix)]

use std::{
    io::Read,
    net::{Ipv4Addr, SocketAddr, TcpListener},
    process::{Child, Command, Stdio},
    time::Duration,
};
use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn candidate_port() -> TcpListener {
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap()
}

async fn wait_for_health(client: &reqwest::Client, health_addr: SocketAddr) {
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            if let Ok(probe) = client
                .get(format!("http://{health_addr}/healthz"))
                .send()
                .await
            {
                assert_eq!(probe.status(), 200);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

async fn graceful_stop(signal: &str) {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(403)
                .set_body_string("fixture-secret")
                .set_delay(Duration::from_secs(1)),
        )
        .expect(1)
        .mount(&upstream)
        .await;
    let webhook = candidate_port();
    let health = candidate_port();
    let webhook_addr = webhook.local_addr().unwrap();
    let health_addr = health.local_addr().unwrap();
    drop((webhook, health));
    let mut child = Server(
        Command::new(env!("CARGO_BIN_EXE_njalla-webhook"))
            .current_dir("/")
            .env_clear()
            .env("NJALLA_API_URL", upstream.uri())
            .env("NJALLA_API_TOKEN", "fixture-secret")
            .env("DOMAIN_FILTER", "example.test")
            .env("WEBHOOK_PORT", webhook_addr.port().to_string())
            .env("WEBHOOK_HEALTH_PORT", health_addr.port().to_string())
            .env("RUST_LOG", "trace")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );

    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(4))
        .build()
        .unwrap();
    wait_for_health(&client, health_addr).await;
    assert_eq!(
        client
            .get(format!("http://{health_addr}/records"))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    assert_eq!(
        client
            .get(format!("http://{webhook_addr}/healthz"))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );

    let read = tokio::spawn(async move {
        client
            .get(format!(
                "http://{webhook_addr}/records?zone=example.test&extra=fixture-secret"
            ))
            .send()
            .await
            .unwrap()
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        while upstream.received_requests().await.unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(Command::new("kill")
        .args([signal, &child.0.id().to_string()])
        .status()
        .unwrap()
        .success());
    let response = read.await.unwrap();
    assert_eq!(response.status(), 502);
    assert!(!response.text().await.unwrap().contains("fixture-secret"));

    let status = tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                break status;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(status.success());
    let mut logs = String::new();
    child
        .0
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut logs)
        .unwrap();
    child
        .0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut logs)
        .unwrap();
    assert!(logs.contains("Request failed"));
    assert!(!logs.contains("fixture-secret"));
}

#[tokio::test]
async fn sigterm_drains_requests_and_keeps_health_routes_separate() {
    graceful_stop("-TERM").await;
}

#[tokio::test]
async fn sigint_drains_requests_and_keeps_health_routes_separate() {
    graceful_stop("-INT").await;
}

#[tokio::test]
async fn njalla_https_uses_environment_proxy_and_respects_no_proxy() {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

    for bypass in [false, true] {
        let upstream = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let proxy = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let upstream_addr = upstream.local_addr().unwrap();
        let proxy_addr = proxy.local_addr().unwrap();
        let webhook = candidate_port();
        let webhook_addr = webhook.local_addr().unwrap();
        drop(webhook);
        let mut command = Command::new(env!("CARGO_BIN_EXE_njalla-webhook"));
        command
            .current_dir("/")
            .env_clear()
            .env("NJALLA_API_URL", format!("https://{upstream_addr}/"))
            .env("NJALLA_API_TOKEN", "fixture-secret")
            .env("NJALLA_MAX_RETRIES", "0")
            .env("NJALLA_RETRY_BASE_MS", "0")
            .env("WEBHOOK_PORT", webhook_addr.port().to_string())
            .env("HTTPS_PROXY", format!("http://{proxy_addr}"))
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if bypass {
            command.env("NO_PROXY", upstream_addr.ip().to_string());
        }
        let _server = Server(command.spawn().unwrap());
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(4))
            .build()
            .unwrap();
        wait_for_health(&client, webhook_addr).await;
        let probe = client.get(format!("http://{webhook_addr}/ready")).send();
        let check_route = async {
            let (mut stream, proxied) = tokio::select! {
                incoming = upstream.accept() => (incoming.unwrap().0, false),
                incoming = proxy.accept() => (incoming.unwrap().0, true),
            };
            assert_eq!(proxied, !bypass);
            if proxied {
                let mut line = String::new();
                BufReader::new(stream).read_line(&mut line).await.unwrap();
                assert_eq!(line, format!("CONNECT {upstream_addr} HTTP/1.1\r\n"));
            } else {
                assert_eq!(stream.read_u8().await.unwrap(), 22);
            }
        };
        let (response, ()) = tokio::time::timeout(Duration::from_secs(4), async {
            tokio::join!(probe, check_route)
        })
        .await
        .unwrap();
        assert_eq!(response.unwrap().status(), 502);
    }
}

//! Read-only negotiation shared by service startup, checks and status clients.
use super::{Client, StatusCode, client, decode};
use std::time::Duration;

pub(crate) const TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Problem {
    Stopped,
    Unavailable,
    Incompatible,
}

impl Problem {
    pub(super) fn unreachable() -> Self {
        if crate::daemon::is_running() {
            Self::Unavailable
        } else {
            Self::Stopped
        }
    }

    pub(crate) fn label(self) -> String {
        match self {
            Self::Stopped => crate::tr!(crate::keys::CONSOLE_OVERVIEW_LKIT_DAEMON_NOT_RUNNING),
            Self::Unavailable => crate::tr!("tasks.control_unavailable"),
            Self::Incompatible => crate::tr!("tasks.incompatible"),
        }
    }

    pub(crate) fn hint(self) -> String {
        match self {
            Self::Stopped => crate::tr!(crate::keys::CHECK_LKIT_DAEMON_DEPLOY_HINT),
            Self::Unavailable => crate::tr!("tasks.control_hint"),
            Self::Incompatible => crate::tr!("tasks.incompatible_hint"),
        }
    }
}

#[derive(serde::Deserialize)]
struct Info {
    protocol_version: u64,
    #[serde(default)]
    capabilities: Vec<String>,
}

async fn negotiate(client: &Client) -> Result<(), Problem> {
    let response = client
        .get("http://localhost/v1/info")
        .send()
        .await
        .map_err(|_| Problem::Unavailable)?;
    match response.status() {
        StatusCode::OK => {}
        StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED => {
            return Err(Problem::Incompatible);
        }
        _ => return Err(Problem::Unavailable),
    }
    let info: Info = decode(response).await.map_err(|_| Problem::Unavailable)?;
    if info.protocol_version != 1
        || !["state", "events", "operations"]
            .iter()
            .all(|key| info.capabilities.iter().any(|cap| cap == key))
    {
        return Err(Problem::Incompatible);
    }
    Ok(())
}

async fn bounded(client: &Client, budget: Duration) -> Result<(), Problem> {
    tokio::time::timeout(budget.min(TIMEOUT), negotiate(client))
        .await
        .unwrap_or(Err(Problem::Unavailable))
}

pub(super) async fn probe(client: &Client) -> Result<(), Problem> {
    match bounded(client, TIMEOUT).await {
        Err(Problem::Unavailable) => Err(Problem::unreachable()),
        result => result,
    }
}

pub(crate) fn check(budget: Duration) -> Result<(), Problem> {
    super::blocking(
        async {
            let client = client().map_err(|_| Problem::Unavailable)?;
            bounded(&client, budget).await
        },
        Problem::Unavailable,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn endpoint() -> (Client, tokio::net::TcpListener) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = Client::builder()
            .no_proxy()
            .resolve("localhost", listener.local_addr().unwrap())
            .build()
            .unwrap();
        (client, listener)
    }

    async fn reply(status: u16, body: &str) -> Result<(), Problem> {
        let (client, listener) = endpoint().await;
        let serve = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0; 2048];
            let n = socket.read(&mut buf).await.unwrap();
            assert!(buf[..n].starts_with(b"GET /v1/info "));
            socket.write_all(format!("HTTP/1.1 {status} Test\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
        };
        tokio::join!(negotiate(&client), serve).0
    }

    #[tokio::test]
    async fn protocol_and_core_capabilities_matter_not_build_version() {
        let info = r#"{"protocol_version":1,"lkit_version":"9.0","capabilities":["operations","future","state","events"]}"#;
        assert_eq!(reply(200, info).await, Ok(()));
        for invalid in [
            info.replace(":1", ":2"),
            info.replace("operations", "other"),
            info.replace("state", "other"),
            info.replace("events", "other"),
            r#"{"protocol_version":1}"#.into(),
        ] {
            assert_eq!(reply(200, &invalid).await, Err(Problem::Incompatible));
        }
        assert_eq!(reply(404, "").await, Err(Problem::Incompatible));
        assert_eq!(reply(503, "").await, Err(Problem::Unavailable));
        assert_eq!(reply(200, "{").await, Err(Problem::Unavailable));
    }

    #[tokio::test]
    async fn stalled_body_is_bounded_by_the_probe_deadline() {
        let (client, listener) = endpoint().await;
        let serve = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 40\r\n\r\n{")
                .await
                .unwrap();
            std::future::pending::<()>().await
        };
        tokio::select! {
            outcome = bounded(&client, Duration::from_millis(100)) => assert_eq!(outcome, Err(Problem::Unavailable)),
            _ = serve => panic!("server exited"),
            _ = tokio::time::sleep(Duration::from_secs(2)) => panic!("probe timeout ignored"),
        }
    }
}

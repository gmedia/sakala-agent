//! Uploads the file with the URL the control plane signed, straight to RustFS
//! on this node. The signature covers the public `Host`, which is sent along.

use std::{
    io::{Seek, SeekFrom},
    net::SocketAddr,
    time::Duration,
};

use reqwest::{
    Body, Client, StatusCode,
    header::{CONTENT_LENGTH, HOST},
    redirect::Policy,
};
use sakala_agent_core::ports::RuntimeExecutionError;
use sakala_agent_protocol::{ExportUploadUrl, export_error_codes};
use tokio::time::Instant;

use super::dump::DumpFile;

/// Everything after the dump, with retries. Together with the longest dump it
/// stays inside the command's 15 minutes.
const UPLOAD_LIMIT: Duration = Duration::from_secs(210);

/// Pauses before the second and later attempts. RustFS 1.0.6 answers the first
/// write after a quota change with `503 SlowDown`, and counts a deleted file
/// against the quota for another 10 to 20 seconds.
const PAUSES: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(5),
    Duration::from_secs(10),
    Duration::from_secs(20),
];

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Part of an error answer that is read to recognise a full bucket.
const ANSWER_BYTES: usize = 4 * 1_024;
const QUOTA_MARKER: &str = "quota exceeded";

/// Why one attempt failed.
#[derive(Debug, Eq, PartialEq)]
enum Refusal {
    Full,
    Status(StatusCode),
    /// Kept without the reason: a client error can quote the URL.
    Unreachable,
}

impl Refusal {
    fn is_temporary(&self) -> bool {
        match self {
            Self::Full | Self::Unreachable => true,
            Self::Status(status) => status.is_server_error(),
        }
    }

    fn into_error(self) -> RuntimeExecutionError {
        let (code, message) = match self {
            Self::Full => (
                export_error_codes::STORAGE_FULL,
                "the export bucket has no room for the file".to_owned(),
            ),
            Self::Status(status) => (
                export_error_codes::UPLOAD_FAILED,
                format!(
                    "the file could not be uploaded: HTTP status {}",
                    status.as_u16()
                ),
            ),
            Self::Unreachable => (
                export_error_codes::UPLOAD_FAILED,
                "the file could not be uploaded: the object storage did not answer".to_owned(),
            ),
        };
        RuntimeExecutionError::new(code, message)
    }
}

pub async fn put(
    address: SocketAddr,
    url: &ExportUploadUrl,
    file: &DumpFile,
) -> Result<(), RuntimeExecutionError> {
    put_with(address, url, file, &PAUSES).await
}

async fn put_with(
    address: SocketAddr,
    url: &ExportUploadUrl,
    file: &DumpFile,
    pauses: &[Duration],
) -> Result<(), RuntimeExecutionError> {
    // No proxy and no redirect: the file goes to this address or nowhere.
    let client = Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .build()
        .map_err(|_| Refusal::Unreachable.into_error())?;
    let deadline = Instant::now() + UPLOAD_LIMIT;
    let mut pauses = pauses.iter();
    loop {
        let attempt = tokio::time::timeout_at(deadline, attempt(&client, address, url, file))
            .await
            .unwrap_or(Err(Refusal::Unreachable));
        let Err(refusal) = attempt else {
            return Ok(());
        };
        match pauses.next() {
            Some(pause) if refusal.is_temporary() && Instant::now() + *pause < deadline => {
                tokio::time::sleep(*pause).await;
            }
            _ => return Err(refusal.into_error()),
        }
    }
}

async fn attempt(
    client: &Client,
    address: SocketAddr,
    url: &ExportUploadUrl,
    file: &DumpFile,
) -> Result<(), Refusal> {
    let mut body = file.file.try_clone().map_err(|_| Refusal::Unreachable)?;
    body.seek(SeekFrom::Start(0))
        .map_err(|_| Refusal::Unreachable)?;
    let response = client
        .put(format!("http://{address}{}", url.expose_path_and_query()))
        .header(HOST, url.host_header())
        .header(CONTENT_LENGTH, file.size_bytes)
        .body(Body::from(tokio::fs::File::from_std(body)))
        .send()
        .await
        .map_err(|_| Refusal::Unreachable)?;
    let status = response.status();
    if status.is_success() {
        return Ok(());
    }
    if status == StatusCode::BAD_REQUEST && answer(response).await.contains(QUOTA_MARKER) {
        return Err(Refusal::Full);
    }
    Err(Refusal::Status(status))
}

async fn answer(mut response: reqwest::Response) -> String {
    let mut answer = Vec::new();
    while answer.len() < ANSWER_BYTES {
        match response.chunk().await {
            Ok(Some(chunk)) => answer.extend_from_slice(&chunk),
            _ => break,
        }
    }
    String::from_utf8_lossy(&answer).into_owned()
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use sakala_agent_protocol::ExportDatabasePayload;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{body_string, header, method, path, query_param},
    };

    use super::*;

    const OBJECT: &str = "/x-database-exports/e4000000000-0123456789abcdef0123456789abcdef.dump";
    const NO_PAUSE: [Duration; 2] = [Duration::ZERO; 2];

    fn url() -> ExportUploadUrl {
        ExportDatabasePayload::from_value(&serde_json::json!({
            "database": "p_0123456789abcdef",
            "role": "p_fedcba9876543210",
            "upload_url": format!("https://s3.example.test{OBJECT}?X-Amz-Credential=a%2Fb&X-Amz-Signature=5ecre7"),
            "limits": { "database_bytes": 1, "file_bytes": 1, "timeout_seconds": 1 },
        }))
        .expect("payload")
        .upload_url
    }

    fn file() -> DumpFile {
        let mut file = tempfile::tempfile().expect("file");
        file.write_all(b"dump").expect("write");
        DumpFile {
            file,
            size_bytes: 4,
            sha256: String::new(),
        }
    }

    fn put_of_the_object() -> wiremock::MockBuilder {
        Mock::given(method("PUT"))
            .and(path(OBJECT))
            .and(query_param("X-Amz-Credential", "a/b"))
            .and(query_param("X-Amz-Signature", "5ecre7"))
            .and(header("host", "s3.example.test"))
            .and(header("content-length", "4"))
            .and(body_string("dump"))
    }

    #[tokio::test]
    async fn the_whole_file_is_sent_again_after_a_slowdown_and_a_full_bucket() {
        let server = MockServer::start().await;
        put_of_the_object()
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        put_of_the_object()
            .respond_with(
                ResponseTemplate::new(400)
                    .set_body_string("<Message>Bucket quota exceeded.</Message>"),
            )
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        put_of_the_object()
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;
        put_with(*server.address(), &url(), &file(), &NO_PAUSE)
            .await
            .expect("uploaded");
    }

    #[tokio::test]
    async fn a_refusal_is_final_and_never_names_the_url() {
        for (answer, code, attempts) in [
            (
                ResponseTemplate::new(403).set_body_string("5ecre7"),
                export_error_codes::UPLOAD_FAILED,
                1,
            ),
            (
                ResponseTemplate::new(307).insert_header("location", "http://127.0.0.1:1/"),
                export_error_codes::UPLOAD_FAILED,
                1,
            ),
            (
                ResponseTemplate::new(400).set_body_string("Bucket quota exceeded"),
                export_error_codes::STORAGE_FULL,
                3,
            ),
        ] {
            let server = MockServer::start().await;
            put_of_the_object()
                .respond_with(answer)
                .expect(attempts)
                .mount(&server)
                .await;
            let error = put_with(*server.address(), &url(), &file(), &NO_PAUSE)
                .await
                .expect_err("refused");
            assert_eq!(error.code(), code);
            assert!(!error.to_string().contains("5ecre7"), "{error}");
        }
        let closed: SocketAddr = "127.0.0.1:1".parse().expect("address");
        let error = put_with(closed, &url(), &file(), &NO_PAUSE)
            .await
            .expect_err("unreachable");
        assert!(!error.to_string().contains("5ecre7"), "{error}");
        assert!(!error.to_string().contains(OBJECT), "{error}");
    }
}

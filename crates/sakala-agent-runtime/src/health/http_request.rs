//! One HTTP request from the router container to a workload, for the
//! readiness probe and the host check.
//!
//! The request runs inside the router because the host binary cannot reach
//! container addresses under rootless Docker, and because that is the path the
//! route will use. It is written by hand and sent with BusyBox `nc`, so the
//! router never follows a redirect to an address the app chose, and the reply
//! comes back raw on stdout. What happened is read from two things only: the
//! status line, parsed with `httparse`, and the script's exit code. No tool's
//! error text is matched.
//!
//! Verified on 2026-11-30 against the router images Sakala pins (caddy
//! 2.11.3-alpine and 2.11.9-alpine, BusyBox v1.37.0, both with `nc`, `getent`,
//! and `timeout`): a refused, unreachable, or silent port, an empty or non-HTTP
//! reply, an unresolvable name, and replies of 200, 204, 302, 403, 404, 500,
//! and 503 are classified exactly as the earlier `wget` probe classified them.

use crate::CommandSpec;

/// Enough for the status line, headers, and the start of a body that names a
/// refused host.
pub(crate) const MAX_REPLY_BYTES: usize = 4096;
/// The script ran the request. The reply, if any, is on stdout.
pub(crate) const EXIT_DONE: i32 = 0;
/// `docker exec` itself failed, for example because the router is missing or
/// stopped. The script never exits with 1.
pub(crate) const EXIT_DOCKER_EXEC_FAILED: i32 = 1;
/// The workload's name does not resolve from the router.
pub(crate) const EXIT_UNRESOLVED: i32 = 3;
/// No connection, or it ended before the whole reply was read: refused,
/// unreachable, timed out, or cut off at `MAX_REPLY_BYTES`. Whatever arrived
/// is still on stdout.
pub(crate) const EXIT_NO_CONNECTION: i32 = 4;
/// `nc`, `getent`, or `timeout` is missing from the router image. `docker exec`
/// reports a missing `sh` as 126 or 127 as well.
pub(crate) const EXIT_TOOL_MISSING: i32 = 127;
pub(crate) const EXIT_NOT_EXECUTABLE: i32 = 126;
/// User-Agent of the readiness probe and the host check, which names the
/// Agent in the app's logs.
pub(crate) const READINESS_USER_AGENT: &str = "sakala-agent-readiness";
/// User-Agent of the uptime probe. The control plane hides log lines that
/// contain it from runtime log search by default, so it is part of the
/// contract.
pub(crate) const UPTIME_USER_AGENT: &str = "sakala-uptime";

/// Positional parameters: `$1` `Host` header, `$2` `Accept` header, `$3`
/// workload name, `$4` port, `$5` seconds the whole request may take, `$6`
/// most reply bytes kept, `$7` `User-Agent` header. Values never become part
/// of the script. The user agent names the Agent in app logs.
///
/// BusyBox `nc -w` waits twice its value after the request is sent, so
/// `timeout` bounds the request instead, as `wget -T` did. `pipefail` makes a
/// failed `nc` the script's failure although `head` succeeded.
const REQUEST_SCRIPT: &str = concat!(
    "command -v nc >/dev/null && command -v getent >/dev/null && command -v timeout >/dev/null || exit 127\n",
    "getent hosts \"$3\" >/dev/null || exit 3\n",
    "set -o pipefail\n",
    "printf 'GET / HTTP/1.1\\r\\nHost: %s\\r\\nUser-Agent: %s\\r\\nAccept: %s\\r\\nConnection: close\\r\\n\\r\\n' \"$1\" \"$7\" \"$2\"",
    " | timeout \"$5\" nc \"$3\" \"$4\" | head -c \"$6\" || exit 4\n",
);

/// The headers of one request that are not fixed.
pub(crate) struct RequestHeaders<'a> {
    pub host: &'a str,
    pub accept: &'a str,
    pub user_agent: &'a str,
}

/// `docker exec` of one `GET /` to `container:port` with the given headers,
/// bounded to `read_seconds`. The request goes straight from the router
/// container to the workload's port; it never passes through the router's own
/// HTTP server, so the router's request counters do not see it.
pub(crate) fn command(
    router_container: &str,
    container: &str,
    port: u16,
    headers: &RequestHeaders<'_>,
    read_seconds: u64,
) -> CommandSpec {
    CommandSpec::new("docker")
        .arg("exec")
        .arg(router_container)
        .arg("sh")
        .arg("-c")
        .arg(REQUEST_SCRIPT)
        .arg("sh")
        .arg(headers.host)
        .arg(headers.accept)
        .arg(container)
        .arg(port.to_string())
        .arg(read_seconds.to_string())
        .arg(MAX_REPLY_BYTES.to_string())
        .arg(headers.user_agent)
}

/// The status code of the reply's status line, once that line is complete.
/// Headers and body are not needed and may be cut off. Anything that is not
/// an HTTP/1.x status line is `None`.
pub(crate) fn status(reply: &str) -> Option<u16> {
    // No header slots: parsing stops after the status line, which is filled in
    // before the first header is read.
    let mut response = httparse::Response::new(&mut []);
    let _ = response.parse(reply.as_bytes());
    response.reason.and(response.code)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Replies as `nc` printed them in caddy:2.11.9-alpine against Caddy
    // `respond` sites on 2026-11-30.
    const OK_REPLY: &str = "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nServer: Caddy\r\nDate: Mon, 30 Nov 2026 11:55:31 GMT\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
    const REDIRECT_REPLY: &str = "HTTP/1.1 302 Found\r\nLocation: http://outside.invalid/\r\nServer: Caddy\r\nDate: Mon, 30 Nov 2026 11:55:32 GMT\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    const NO_CONTENT_REPLY: &str = "HTTP/1.1 204 No Content\r\nServer: Caddy\r\nDate: Mon, 30 Nov 2026 11:55:38 GMT\r\nConnection: close\r\n\r\n";

    #[test]
    fn reads_the_status_of_complete_replies() {
        assert_eq!(status(OK_REPLY), Some(200));
        assert_eq!(status(REDIRECT_REPLY), Some(302));
        assert_eq!(status(NO_CONTENT_REPLY), Some(204));
        assert_eq!(status("HTTP/1.0 404 Not Found\r\n\r\n"), Some(404));
        assert_eq!(status("HTTP/1.1 503 \r\n\r\n"), Some(503));
    }

    #[test]
    fn a_reply_cut_off_after_the_status_line_still_has_a_status() {
        assert_eq!(status("HTTP/1.1 500 Internal Server Error\r\n"), Some(500));
        assert_eq!(
            status("HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Le"),
            Some(200)
        );
    }

    #[test]
    fn a_header_value_cannot_spoof_the_status() {
        assert_eq!(
            status("HTTP/1.1 503 Service Unavailable\r\nX-Spoof: HTTP/1.1 200 OK\r\n\r\n"),
            Some(503)
        );
    }

    #[test]
    fn anything_but_a_complete_status_line_has_no_status() {
        for reply in [
            "",
            "garbage\n",
            "HTTP/1.1 20",
            "HTTP/1.1 200",
            "HTTP/2 200\r\n\r\n",
            "HTTP/1.1 abc Nope\r\n\r\n",
            "sh: nc: not found\n",
            "Error response from daemon: No such container: router\n",
        ] {
            assert_eq!(status(reply), None, "{reply:?}");
        }
    }

    #[test]
    fn values_reach_the_script_only_as_parameters() {
        let command = command(
            "sakala-caddy",
            "sakala-app-1",
            3000,
            &RequestHeaders {
                host: "a.sakala.app",
                accept: "text/html,*/*",
                user_agent: UPTIME_USER_AGENT,
            },
            5,
        );
        let arguments = command
            .args
            .iter()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            arguments[..5],
            ["exec", "sakala-caddy", "sh", "-c", REQUEST_SCRIPT]
        );
        assert_eq!(
            arguments[5..],
            [
                "sh",
                "a.sakala.app",
                "text/html,*/*",
                "sakala-app-1",
                "3000",
                "5",
                "4096",
                "sakala-uptime"
            ]
        );
        assert!(!REQUEST_SCRIPT.contains("a.sakala.app"));
        assert!(!REQUEST_SCRIPT.contains(UPTIME_USER_AGENT));
        assert!(!REQUEST_SCRIPT.contains(READINESS_USER_AGENT));
    }

    #[test]
    fn the_script_exits_with_the_documented_codes() {
        assert!(REQUEST_SCRIPT.contains(&format!("|| exit {EXIT_TOOL_MISSING}\n")));
        assert!(REQUEST_SCRIPT.contains(&format!("|| exit {EXIT_UNRESOLVED}\n")));
        assert!(REQUEST_SCRIPT.contains(&format!("|| exit {EXIT_NO_CONNECTION}\n")));
        assert!(!REQUEST_SCRIPT.contains(&format!("exit {EXIT_DOCKER_EXEC_FAILED}\n")));
        assert_eq!(EXIT_DONE, 0);
    }
}

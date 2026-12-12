//! Renders a validated route table into the Caddyfile fragment Edge owns.
//!
//! The fragment holds routes only. The host Caddyfile imports it inside its
//! wildcard site, which keeps the certificate (DNS-01), the listener, and the
//! answer for unknown hosts in static configuration:
//!
//! ```caddyfile
//! *.sakala.app {
//!     tls { dns cloudflare {env.CLOUDFLARE_API_TOKEN} }
//!     import /var/lib/sakala-edge/routes.caddy
//!     handle { respond "Not found" 404 }
//! }
//! ```
//!
//! Each project becomes a named `host` matcher and a `handle` block that proxies
//! to its nodes. Caddy keeps the request's `Host` header by default, which the
//! node router needs to pick the project. Every interpolated value was checked
//! by [`crate::table::RoutePolicy`]: hosts are `a-z0-9-.`, upstreams are IP
//! socket addresses, and the project id is a UUID, so none can carry
//! whitespace, braces, quotes, or a newline into the file.
//!
//! With the hold enabled ([`crate::hold`]), each route also gets a block before
//! its usual one, for `GET` page navigations only. It proxies as usual; a 503
//! carrying the waking marker goes to the hold handler on its unix socket,
//! and once the handler answers 204, the request is proxied to the nodes
//! again. The nodes are a second upstream of the handler's proxy, so a
//! handler that is down sends the request to the nodes, and the visitor gets
//! the waking page instead of a 502. The socket path passed
//! [`crate::hold::check_socket_path`]. Without the hold, the file is what it
//! was before the hold existed, byte for byte.
//!
//! With crawlers held as well, each route gets a second block after the
//! navigation block, for a `GET` whose `User-Agent` names Googlebot or
//! bingbot, for any path. It is the same block, but its proxy to the handler
//! sets [`HOLD_KIND_HEADER`] to [`CRAWLER_KIND`] and [`PEER_HEADER`] to the
//! TCP peer Caddy saw, so the handler can verify the crawler; `header_up`
//! replaces whatever the client sent. The navigation block then sets
//! [`HOLD_KIND_HEADER`] to [`NAVIGATION_KIND`], so a client cannot pass a
//! navigation off as a crawler. A browser navigation that names a crawler
//! still takes the navigation block, which comes first. Without crawlers,
//! the files are what they were before crawlers could be held, byte for
//! byte.

use std::{fmt::Write as _, time::Duration};

use crate::{
    hold::{
        CADDY_KEEPALIVE, CRAWLER_KIND, HOLD_KIND_HEADER, HoldRender, NAVIGATION_KIND, PEER_HEADER,
        SLEEPING_HEADER, SLEEPING_WAKING, crawler::Crawler,
    },
    table::{CustomRoutes, Route, RouteTable},
};

/// First line of every generated file, so an operator who opens it knows not to
/// edit it by hand.
pub const GENERATED_HEADER: &str =
    "# Managed by sakala-edge. Do not edit: the next sync replaces this file.";
/// Prefix of the matcher name of each route. The rest is the host with dots
/// turned into underscores, which is unique because hosts never hold `_`.
const MATCHER_PREFIX: &str = "@sakala_edge_";

/// How Edge picks a node: the one with the fewest requests in flight. Same
/// policy as the node router uses between replicas.
const LB_POLICY: &str = "least_conn";
/// How long one request keeps looking for a node that answers it. A request that
/// reaches a node that went away is sent to another one inside this window
/// instead of failing. Same window as the node router between replicas, which
/// measured about three seconds for a request on a dead kept-alive connection.
const LB_TRY_DURATION: Duration = Duration::from_secs(5);
/// Pause between two of those attempts.
const LB_TRY_INTERVAL: Duration = Duration::from_millis(250);
/// How long a node that failed a request gets no requests: Caddy's passive
/// health check. Kept short for the same reason as on the node: Caddy does not
/// fall back to a node it marked down, so a failure that hits every node at once
/// makes the site answer 503 for this long.
const FAIL_DURATION: Duration = Duration::from_secs(10);

/// Prefix of the matcher name of each route's hold block. It differs from
/// [`MATCHER_PREFIX`] before the host starts, so no host's hold matcher can
/// share a name with another host's route matcher.
const HOLD_MATCHER_PREFIX: &str = "@sakala_hold_";
/// The hold matcher inside a custom domain site, which has its own scope and
/// already matches its host.
const CUSTOM_HOLD_MATCHER: &str = "@sakala_hold";
/// Only page navigations are held: a browser loading a page sends
/// `Sec-Fetch-Mode: navigate` with a `GET`. Fetches, `HEAD`, other methods,
/// WebSocket upgrades, and clients that send no such header are not.
const HELD_METHOD: &str = "GET";
const NAVIGATION_HEADER: &str = "Sec-Fetch-Mode";
const NAVIGATION_MODE: &str = "navigate";
/// Prefix of the matcher name of each route's crawler block. Like
/// [`HOLD_MATCHER_PREFIX`], it differs from the other prefixes before the
/// host starts.
const CRAWLER_MATCHER_PREFIX: &str = "@sakala_crawler_";
/// The crawler matcher inside a custom domain site.
const CUSTOM_CRAWLER_MATCHER: &str = "@sakala_crawler";
/// The request header the crawler block matches, with a pattern built from
/// [`Crawler::ALL`] by [`crawler_pattern`].
const USER_AGENT_HEADER: &str = "User-Agent";
/// Caddy's placeholder for the TCP peer of the request, without the port.
/// Unlike `{http.request.client_ip}` it never comes from a header.
const PEER_PLACEHOLDER: &str = "{http.request.remote.host}";
/// Response matcher for the waking page of a node.
const WAKING_MATCHER: &str = "@sakala_edge_waking";
const WAKING_STATUS: u16 = 503;
/// Response matcher for the handler's answer once a hold ended.
const RELEASED_MATCHER: &str = "@sakala_edge_released";
const RELEASED_STATUS: u16 = 204;
/// How Caddy writes a unix socket upstream: this prefix and the path.
const UNIX_UPSTREAM_PREFIX: &str = "unix/";
/// The handler first, the nodes only when it cannot be reached.
const HOLD_LB_POLICY: &str = "first";
/// How long the handler's proxy keeps retrying, beyond the longest hold. A
/// handler that dies during a hold, and a socket left by a dead handler, send
/// the request to the nodes inside this window; measured on Caddy 2.11.3, a
/// window of only one second turned a handler crash three seconds into a hold
/// into a 502.
const HOLD_TRY_MARGIN: Duration = Duration::from_secs(5);
/// Pause between those attempts.
const HOLD_TRY_INTERVAL: Duration = Duration::from_millis(100);
/// How long a handler that could not be reached gets no requests.
const HOLD_FAIL_DURATION: Duration = Duration::from_secs(5);
/// How long Caddy waits for the handler's answer beyond the longest hold.
/// A handler that hangs is then given up on, and the request goes to the
/// nodes within [`HOLD_TRY_MARGIN`].
const HOLD_RESPONSE_MARGIN: Duration = Duration::from_secs(2);
const _: () = assert!(HOLD_RESPONSE_MARGIN.as_secs() < HOLD_TRY_MARGIN.as_secs());

/// Snippet every custom domain site imports. The host Caddyfile of the Edge
/// defines it before importing the custom domains file, with the certificate
/// issuer for names outside Sakala's zones (Let's Encrypt over HTTP-01 or
/// TLS-ALPN-01 in `sakala-deployment`). Renaming it breaks every Edge host.
pub const CUSTOM_DOMAIN_TLS_SNIPPET: &str = "sakala_custom_domain_tls";
/// Snippet a custom domain without a workload imports in place of a proxy:
/// the branded not-found page the host Caddyfile also serves for an unknown
/// project, with its status 404 and headers. The site keeps its certificate,
/// so the visitor gets an honest page instead of a TLS error. Defined by the
/// host Caddyfile next to [`CUSTOM_DOMAIN_TLS_SNIPPET`].
pub const NOT_FOUND_SNIPPET: &str = "sakala_not_found";

/// The full file for `table`. The same routes always render the same bytes,
/// which is how Edge tells whether Caddy needs a reload at all. The revision
/// and generation time stay out of the file for that reason: a new revision
/// with the same routes must not reload Caddy. They are in `status.json`.
/// With `hold`, every route also gets its hold block, before its usual one.
#[must_use]
pub fn render(table: &RouteTable, hold: Option<&HoldRender>) -> String {
    let mut content = format!("{GENERATED_HEADER}\n# Routes: {}\n", table.routes().len());
    for route in table.routes() {
        content.push('\n');
        render_route(&mut content, route, hold);
    }
    content
}

fn render_route(content: &mut String, route: &Route, hold: Option<&HoldRender>) {
    let id = route.host.replace('.', "_");
    let _ = writeln!(content, "# Project {}", route.project_id);
    if let Some(hold) = hold {
        render_hold(
            content,
            0,
            &format!("{HOLD_MATCHER_PREFIX}{id}"),
            Some(&route.host),
            route,
            hold,
            HoldBlock::Navigation,
        );
        if hold.crawlers {
            render_hold(
                content,
                0,
                &format!("{CRAWLER_MATCHER_PREFIX}{id}"),
                Some(&route.host),
                route,
                hold,
                HoldBlock::Crawler,
            );
        }
    }
    let matcher = format!("{MATCHER_PREFIX}{id}");
    let _ = writeln!(content, "{matcher} host {}", route.host);
    let _ = writeln!(content, "handle {matcher} {{");
    render_proxy(content, 1, route);
    content.push_str("}\n");
}

/// One `reverse_proxy` line at `depth` tabs, with balancing options when the
/// route has more than one node.
fn render_proxy(content: &mut String, depth: usize, route: &Route) {
    indent(content, depth);
    content.push_str("reverse_proxy");
    for upstream in &route.upstreams {
        let _ = write!(content, " {upstream}");
    }
    // One node has nobody to fail over to, and marking it down would only turn
    // one failed request into ten seconds of 503.
    if route.upstreams.len() > 1 {
        content.push_str(" {\n");
        render_balancing(content, depth + 1);
        indent(content, depth);
        content.push('}');
    }
    content.push('\n');
}

fn render_balancing(content: &mut String, depth: usize) {
    for line in [
        format!("lb_policy {LB_POLICY}"),
        format!("lb_try_duration {}", caddy_duration(LB_TRY_DURATION)),
        format!("lb_try_interval {}", caddy_duration(LB_TRY_INTERVAL)),
        format!("fail_duration {}", caddy_duration(FAIL_DURATION)),
    ] {
        push_line(content, depth, &line);
    }
}

/// Which requests a hold block takes.
#[derive(Clone, Copy)]
enum HoldBlock {
    /// `GET` page navigations.
    Navigation,
    /// `GET` requests whose `User-Agent` names a crawler.
    Crawler,
}

/// `(?i)\b(googlebot|bingbot)\b`: a crawler's word, case ignored. The words
/// are lowercase ASCII letters, so nothing in them means anything to Caddy.
fn crawler_pattern() -> String {
    let words = Crawler::ALL
        .iter()
        .map(|crawler| crawler.token())
        .collect::<Vec<_>>()
        .join("|");
    format!("(?i)\\b({words})\\b")
}

/// The hold block of `route` at `depth` tabs: a matcher named `matcher` for
/// the requests of `block`, limited to `host` when given, and a `handle` that
/// proxies like the route, sends a waking 503 to the hold handler, and
/// proxies again once the handler answers 204. The empty `handle_response`
/// for the 204 is what passes the request on to the second proxy.
fn render_hold(
    content: &mut String,
    depth: usize,
    matcher: &str,
    host: Option<&str>,
    route: &Route,
    hold: &HoldRender,
    block: HoldBlock,
) {
    push_line(content, depth, &format!("{matcher} {{"));
    if let Some(host) = host {
        push_line(content, depth + 1, &format!("host {host}"));
    }
    push_line(content, depth + 1, &format!("method {HELD_METHOD}"));
    let condition = match block {
        HoldBlock::Navigation => format!("header {NAVIGATION_HEADER} {NAVIGATION_MODE}"),
        HoldBlock::Crawler => format!("header_regexp {USER_AGENT_HEADER} {}", crawler_pattern()),
    };
    push_line(content, depth + 1, &condition);
    push_line(content, depth, "}");
    push_line(content, depth, &format!("handle {matcher} {{"));

    let upstreams = route
        .upstreams
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(" ");
    let proxy = depth + 1;
    push_line(content, proxy, &format!("reverse_proxy {upstreams} {{"));
    if route.upstreams.len() > 1 {
        render_balancing(content, proxy + 1);
    }
    let response = proxy + 1;
    push_line(content, response, &format!("{WAKING_MATCHER} {{"));
    push_line(content, response + 1, &format!("status {WAKING_STATUS}"));
    push_line(
        content,
        response + 1,
        &format!("header {SLEEPING_HEADER} {SLEEPING_WAKING}"),
    );
    push_line(content, response, "}");
    push_line(
        content,
        response,
        &format!("handle_response {WAKING_MATCHER} {{"),
    );

    let handler = response + 1;
    push_line(
        content,
        handler,
        &format!(
            "reverse_proxy {UNIX_UPSTREAM_PREFIX}{} {upstreams} {{",
            hold.socket.display()
        ),
    );
    let options = handler + 1;
    for line in [
        format!("lb_policy {HOLD_LB_POLICY}"),
        format!(
            "lb_try_duration {}",
            caddy_duration(hold.timeout + HOLD_TRY_MARGIN)
        ),
        format!("lb_try_interval {}", caddy_duration(HOLD_TRY_INTERVAL)),
        format!("fail_duration {}", caddy_duration(HOLD_FAIL_DURATION)),
    ] {
        push_line(content, options, &line);
    }
    if hold.crawlers {
        let kind = match block {
            HoldBlock::Navigation => NAVIGATION_KIND,
            HoldBlock::Crawler => CRAWLER_KIND,
        };
        push_line(
            content,
            options,
            &format!("header_up {HOLD_KIND_HEADER} {kind}"),
        );
        if let HoldBlock::Crawler = block {
            push_line(
                content,
                options,
                &format!("header_up {PEER_HEADER} {PEER_PLACEHOLDER}"),
            );
        }
    }
    push_line(content, options, "transport http {");
    push_line(
        content,
        options + 1,
        &format!(
            "response_header_timeout {}",
            caddy_duration(hold.timeout + HOLD_RESPONSE_MARGIN)
        ),
    );
    push_line(
        content,
        options + 1,
        &format!("keepalive {}", caddy_duration(CADDY_KEEPALIVE)),
    );
    push_line(content, options, "}");
    push_line(
        content,
        options,
        &format!("{RELEASED_MATCHER} status {RELEASED_STATUS}"),
    );
    push_line(
        content,
        options,
        &format!("handle_response {RELEASED_MATCHER} {{"),
    );
    push_line(content, options, "}");
    push_line(content, handler, "}");
    render_proxy(content, handler, route);
    push_line(content, response, "}");
    push_line(content, proxy, "}");
    push_line(content, depth, "}");
}

fn indent(content: &mut String, depth: usize) {
    for _ in 0..depth {
        content.push('\t');
    }
}

fn push_line(content: &mut String, depth: usize, line: &str) {
    indent(content, depth);
    content.push_str(line);
    content.push('\n');
}

/// The custom domains file (ADR-024): one top-level site per domain, sorted
/// by host, each importing [`CUSTOM_DOMAIN_TLS_SNIPPET`] and proxying to the
/// project's nodes like its project route. Caddy obtains and renews each
/// site's certificate itself. A site with no node imports
/// [`NOT_FOUND_SNIPPET`] and nothing else. The site trusts
/// no proxy, so Caddy overwrites the forwarded headers as on the wildcard.
/// Hosts passed [`sakala_agent_runtime::CustomDomainPolicy`], so they are
/// `a-z0-9-.` only. With `hold`, a site with nodes gets the hold block before
/// its proxy; Caddy runs a `handle` before a bare `reverse_proxy`.
#[must_use]
pub fn render_custom(custom_routes: &CustomRoutes, hold: Option<&HoldRender>) -> String {
    let routes = custom_routes.routes();
    let mut content = format!("{GENERATED_HEADER}\n# Custom domains: {}\n", routes.len());
    for route in routes {
        let _ = write!(
            content,
            "\n# Project {}\n{} {{\n\timport {CUSTOM_DOMAIN_TLS_SNIPPET}\n",
            route.project_id, route.host
        );
        if route.upstreams.is_empty() {
            let _ = writeln!(content, "\timport {NOT_FOUND_SNIPPET}");
        } else {
            if let Some(hold) = hold {
                render_hold(
                    &mut content,
                    1,
                    CUSTOM_HOLD_MATCHER,
                    None,
                    route,
                    hold,
                    HoldBlock::Navigation,
                );
                if hold.crawlers {
                    render_hold(
                        &mut content,
                        1,
                        CUSTOM_CRAWLER_MATCHER,
                        None,
                        route,
                        hold,
                        HoldBlock::Crawler,
                    );
                }
            }
            render_proxy(&mut content, 1, route);
        }
        content.push_str("}\n");
    }
    content
}

/// A duration in Caddyfile syntax: whole seconds as `5s`, anything finer in
/// milliseconds as `250ms`.
fn caddy_duration(duration: Duration) -> String {
    if duration.subsec_millis() == 0 {
        format!("{}s", duration.as_secs())
    } else {
        format!("{}ms", duration.as_millis())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::table::tests::{PROJECT_A, PROJECT_B, body, policy};

    #[test]
    fn one_upstream_proxies_without_balancing_options() {
        let table = policy()
            .parse(&body(
                json!([{ "host": "blog.sakala.app", "project_id": PROJECT_A,
                         "upstreams": ["10.0.47.201:8180"] }]),
                1,
            ))
            .expect("valid");

        assert_eq!(
            render(&table, None),
            format!(
                "{GENERATED_HEADER}\n\
                 # Routes: 1\n\
                 \n\
                 # Project {PROJECT_A}\n\
                 @sakala_edge_blog_sakala_app host blog.sakala.app\n\
                 handle @sakala_edge_blog_sakala_app {{\n\
                 \treverse_proxy 10.0.47.201:8180\n\
                 }}\n"
            )
        );
    }

    #[test]
    fn several_upstreams_are_balanced_with_passive_health() {
        let table = policy()
            .parse(&body(
                json!([
                    { "host": "shop.staging.sakala.app", "project_id": PROJECT_B,
                      "upstreams": ["10.0.47.202:8180", "[fd00::1]:8180"] },
                    { "host": "blog.sakala.app", "project_id": PROJECT_A,
                      "upstreams": ["10.0.47.201:8180"] },
                ]),
                0,
            ))
            .expect("valid");

        let rendered = render(&table, None);

        assert!(rendered.ends_with(&format!(
            "# Project {PROJECT_B}\n\
             @sakala_edge_shop_staging_sakala_app host shop.staging.sakala.app\n\
             handle @sakala_edge_shop_staging_sakala_app {{\n\
             \treverse_proxy 10.0.47.202:8180 [fd00::1]:8180 {{\n\
             \t\tlb_policy least_conn\n\
             \t\tlb_try_duration 5s\n\
             \t\tlb_try_interval 250ms\n\
             \t\tfail_duration 10s\n\
             \t}}\n\
             }}\n"
        )));
        // Sorted by host, whatever order the API sent.
        assert!(rendered.find("blog.sakala.app") < rendered.find("shop.staging.sakala.app"));
        assert!(rendered.contains("\n# Routes: 2\n"));
    }

    #[test]
    fn the_same_table_renders_the_same_bytes() {
        let table = policy()
            .parse(&body(
                json!([{ "host": "a.sakala.app", "project_id": PROJECT_A, "upstreams": ["10.0.0.1:80"] }]),
                0,
            ))
            .expect("valid");

        assert_eq!(render(&table, None), render(&table.clone(), None));
    }

    #[test]
    fn braces_come_only_from_the_template() {
        let table = policy()
            .parse(&body(
                json!([
                    { "host": "a.sakala.app", "project_id": PROJECT_A,
                      "upstreams": ["10.0.0.1:80", "10.0.0.2:80"] },
                    { "host": "b.sakala.app", "project_id": PROJECT_B, "upstreams": ["10.0.0.3:80"] },
                ]),
                0,
            ))
            .expect("valid");
        let rendered = render(&table, None);

        // Two handle blocks plus one balancing block, each opened and closed once.
        assert_eq!(rendered.matches('{').count(), 3);
        assert_eq!(rendered.matches('}').count(), 3);
    }

    fn custom_table(custom_routes: serde_json::Value) -> RouteTable {
        let mut body: serde_json::Value = serde_json::from_slice(&body(
            json!([{ "host": "a.sakala.app", "project_id": PROJECT_A, "upstreams": ["10.0.0.1:80"] }]),
            0,
        ))
        .expect("json");
        body["custom_routes"] = custom_routes;
        let table = policy()
            .parse(&serde_json::to_vec(&body).expect("json"))
            .expect("valid");
        assert_eq!(table.custom_rejection(), None);
        table
    }

    #[test]
    fn custom_domains_become_sorted_sites_that_import_the_tls_snippet() {
        let table = custom_table(json!([
            { "host": "www.contoh.com", "project_id": PROJECT_B,
              "upstreams": ["10.0.47.201:8180", "10.0.47.202:8180"] },
            { "host": "contoh.net", "project_id": PROJECT_A, "upstreams": ["10.0.47.201:8180"] },
            { "host": "kosong.example.org", "project_id": PROJECT_A, "upstreams": [] },
        ]));

        assert_eq!(
            render_custom(table.custom_routes(), None),
            format!(
                "{GENERATED_HEADER}\n\
                 # Custom domains: 3\n\
                 \n\
                 # Project {PROJECT_A}\n\
                 contoh.net {{\n\
                 \timport sakala_custom_domain_tls\n\
                 \treverse_proxy 10.0.47.201:8180\n\
                 }}\n\
                 \n\
                 # Project {PROJECT_A}\n\
                 kosong.example.org {{\n\
                 \timport sakala_custom_domain_tls\n\
                 \timport sakala_not_found\n\
                 }}\n\
                 \n\
                 # Project {PROJECT_B}\n\
                 www.contoh.com {{\n\
                 \timport sakala_custom_domain_tls\n\
                 \treverse_proxy 10.0.47.201:8180 10.0.47.202:8180 {{\n\
                 \t\tlb_policy least_conn\n\
                 \t\tlb_try_duration 5s\n\
                 \t\tlb_try_interval 250ms\n\
                 \t\tfail_duration 10s\n\
                 \t}}\n\
                 }}\n"
            )
        );
        // The project routes file is unchanged by custom domains.
        assert!(!render(&table, None).contains("contoh"));
    }

    #[test]
    fn no_custom_domains_render_a_file_without_sites() {
        let table = custom_table(json!([]));
        assert_eq!(
            render_custom(table.custom_routes(), None),
            format!("{GENERATED_HEADER}\n# Custom domains: 0\n")
        );
    }

    /// The hold as v0.21.0 shipped it, crawlers off: the tests that pin its
    /// files byte for byte below are unchanged since then.
    fn hold() -> HoldRender {
        HoldRender {
            socket: "/run/sakala-edge/hold.sock".into(),
            timeout: Duration::from_secs(30),
            crawlers: false,
        }
    }

    fn hold_with_crawlers() -> HoldRender {
        HoldRender {
            crawlers: true,
            ..hold()
        }
    }

    #[test]
    fn the_hold_block_comes_before_the_route_and_only_takes_navigations() {
        let table = policy()
            .parse(&body(
                json!([{ "host": "blog.sakala.app", "project_id": PROJECT_A,
                         "upstreams": ["10.0.47.201:8180"] }]),
                1,
            ))
            .expect("valid");

        assert_eq!(
            render(&table, Some(&hold())),
            format!(
                "{GENERATED_HEADER}\n\
                 # Routes: 1\n\
                 \n\
                 # Project {PROJECT_A}\n\
                 @sakala_hold_blog_sakala_app {{\n\
                 \thost blog.sakala.app\n\
                 \tmethod GET\n\
                 \theader Sec-Fetch-Mode navigate\n\
                 }}\n\
                 handle @sakala_hold_blog_sakala_app {{\n\
                 \treverse_proxy 10.0.47.201:8180 {{\n\
                 \t\t@sakala_edge_waking {{\n\
                 \t\t\tstatus 503\n\
                 \t\t\theader Sakala-Sleeping waking\n\
                 \t\t}}\n\
                 \t\thandle_response @sakala_edge_waking {{\n\
                 \t\t\treverse_proxy unix//run/sakala-edge/hold.sock 10.0.47.201:8180 {{\n\
                 \t\t\t\tlb_policy first\n\
                 \t\t\t\tlb_try_duration 35s\n\
                 \t\t\t\tlb_try_interval 100ms\n\
                 \t\t\t\tfail_duration 5s\n\
                 \t\t\t\ttransport http {{\n\
                 \t\t\t\t\tresponse_header_timeout 32s\n\
                 \t\t\t\t\tkeepalive 10s\n\
                 \t\t\t\t}}\n\
                 \t\t\t\t@sakala_edge_released status 204\n\
                 \t\t\t\thandle_response @sakala_edge_released {{\n\
                 \t\t\t\t}}\n\
                 \t\t\t}}\n\
                 \t\t\treverse_proxy 10.0.47.201:8180\n\
                 \t\t}}\n\
                 \t}}\n\
                 }}\n\
                 @sakala_edge_blog_sakala_app host blog.sakala.app\n\
                 handle @sakala_edge_blog_sakala_app {{\n\
                 \treverse_proxy 10.0.47.201:8180\n\
                 }}\n"
            )
        );
    }

    #[test]
    fn the_hold_block_balances_several_nodes_like_the_route() {
        let table = policy()
            .parse(&body(
                json!([{ "host": "shop.sakala.app", "project_id": PROJECT_B,
                         "upstreams": ["10.0.47.202:8180", "[fd00::1]:8180"] }]),
                1,
            ))
            .expect("valid");

        let rendered = render(&table, Some(&hold()));

        assert!(
            rendered.contains(
                "handle @sakala_hold_shop_sakala_app {\n\
                 \treverse_proxy 10.0.47.202:8180 [fd00::1]:8180 {\n\
                 \t\tlb_policy least_conn\n\
                 \t\tlb_try_duration 5s\n\
                 \t\tlb_try_interval 250ms\n\
                 \t\tfail_duration 10s\n\
                 \t\t@sakala_edge_waking {\n"
            ),
            "{rendered}"
        );
        assert!(
            rendered.contains(
                "\t\t\treverse_proxy unix//run/sakala-edge/hold.sock 10.0.47.202:8180 [fd00::1]:8180 {\n"
            ),
            "{rendered}"
        );
        assert!(
            rendered.contains(
                "\t\t\treverse_proxy 10.0.47.202:8180 [fd00::1]:8180 {\n\
                 \t\t\t\tlb_policy least_conn\n\
                 \t\t\t\tlb_try_duration 5s\n\
                 \t\t\t\tlb_try_interval 250ms\n\
                 \t\t\t\tfail_duration 10s\n\
                 \t\t\t}\n\
                 \t\t}\n\
                 \t}\n\
                 }\n\
                 @sakala_edge_shop_sakala_app host shop.sakala.app\n"
            ),
            "{rendered}"
        );
        assert_eq!(rendered.matches('{').count(), rendered.matches('}').count());
        // The route block itself is the one rendered without the hold.
        let plain = render(&table, None);
        let route = &plain[plain.find("@sakala_edge_shop").expect("route")..];
        assert!(rendered.ends_with(route), "{rendered}");
    }

    #[test]
    fn the_hold_timeout_bounds_how_long_caddy_waits_for_the_handler() {
        let table = policy()
            .parse(&body(
                json!([{ "host": "a.sakala.app", "project_id": PROJECT_A, "upstreams": ["10.0.0.1:80"] }]),
                0,
            ))
            .expect("valid");
        let rendered = render(
            &table,
            Some(&HoldRender {
                socket: "/srv/edge/hold.sock".into(),
                timeout: Duration::from_secs(10),
                crawlers: false,
            }),
        );

        assert!(rendered.contains("reverse_proxy unix//srv/edge/hold.sock 10.0.0.1:80 {\n"));
        assert!(rendered.contains("\t\t\t\tlb_try_duration 15s\n"));
        assert!(rendered.contains("\t\t\t\t\tresponse_header_timeout 12s\n"));
    }

    #[test]
    fn custom_domain_sites_with_a_node_get_the_hold_block_before_their_proxy() {
        let table = custom_table(json!([
            { "host": "contoh.net", "project_id": PROJECT_A, "upstreams": ["10.0.47.201:8180"] },
            { "host": "kosong.example.org", "project_id": PROJECT_A, "upstreams": [] },
        ]));

        assert_eq!(
            render_custom(table.custom_routes(), Some(&hold())),
            format!(
                "{GENERATED_HEADER}\n\
                 # Custom domains: 2\n\
                 \n\
                 # Project {PROJECT_A}\n\
                 contoh.net {{\n\
                 \timport sakala_custom_domain_tls\n\
                 \t@sakala_hold {{\n\
                 \t\tmethod GET\n\
                 \t\theader Sec-Fetch-Mode navigate\n\
                 \t}}\n\
                 \thandle @sakala_hold {{\n\
                 \t\treverse_proxy 10.0.47.201:8180 {{\n\
                 \t\t\t@sakala_edge_waking {{\n\
                 \t\t\t\tstatus 503\n\
                 \t\t\t\theader Sakala-Sleeping waking\n\
                 \t\t\t}}\n\
                 \t\t\thandle_response @sakala_edge_waking {{\n\
                 \t\t\t\treverse_proxy unix//run/sakala-edge/hold.sock 10.0.47.201:8180 {{\n\
                 \t\t\t\t\tlb_policy first\n\
                 \t\t\t\t\tlb_try_duration 35s\n\
                 \t\t\t\t\tlb_try_interval 100ms\n\
                 \t\t\t\t\tfail_duration 5s\n\
                 \t\t\t\t\ttransport http {{\n\
                 \t\t\t\t\t\tresponse_header_timeout 32s\n\
                 \t\t\t\t\t\tkeepalive 10s\n\
                 \t\t\t\t\t}}\n\
                 \t\t\t\t\t@sakala_edge_released status 204\n\
                 \t\t\t\t\thandle_response @sakala_edge_released {{\n\
                 \t\t\t\t\t}}\n\
                 \t\t\t\t}}\n\
                 \t\t\t\treverse_proxy 10.0.47.201:8180\n\
                 \t\t\t}}\n\
                 \t\t}}\n\
                 \t}}\n\
                 \treverse_proxy 10.0.47.201:8180\n\
                 }}\n\
                 \n\
                 # Project {PROJECT_A}\n\
                 kosong.example.org {{\n\
                 \timport sakala_custom_domain_tls\n\
                 \timport sakala_not_found\n\
                 }}\n"
            )
        );
    }

    /// The handler proxy of a hold block at four tabs, with the `header_up`
    /// lines between `fail_duration` and `transport`.
    fn handler_proxy(header_up: &str) -> String {
        format!(
            "\t\t\treverse_proxy unix//run/sakala-edge/hold.sock 10.0.47.201:8180 {{\n\
             \t\t\t\tlb_policy first\n\
             \t\t\t\tlb_try_duration 35s\n\
             \t\t\t\tlb_try_interval 100ms\n\
             \t\t\t\tfail_duration 5s\n\
             {header_up}\
             \t\t\t\ttransport http {{\n"
        )
    }

    #[test]
    fn crawlers_get_a_block_after_the_navigation_block_with_the_peer_set_by_caddy() {
        let table = policy()
            .parse(&body(
                json!([{ "host": "blog.sakala.app", "project_id": PROJECT_A,
                         "upstreams": ["10.0.47.201:8180"] }]),
                1,
            ))
            .expect("valid");

        let rendered = render(&table, Some(&hold_with_crawlers()));

        let navigation = rendered
            .find("@sakala_hold_blog_sakala_app {\n")
            .expect("navigation block");
        let crawler = rendered
            .find(
                "@sakala_crawler_blog_sakala_app {\n\
                 \thost blog.sakala.app\n\
                 \tmethod GET\n\
                 \theader_regexp User-Agent (?i)\\b(googlebot|bingbot)\\b\n\
                 }\n\
                 handle @sakala_crawler_blog_sakala_app {\n",
            )
            .expect("crawler block");
        let route = rendered
            .find("@sakala_edge_blog_sakala_app host blog.sakala.app\n")
            .expect("route");
        assert!(navigation < crawler && crawler < route, "{rendered}");
        // The navigation block marks itself, so a client cannot pass a
        // navigation off as a crawler; only the crawler block sends the peer.
        assert_eq!(
            rendered[navigation..crawler]
                .matches(&handler_proxy(
                    "\t\t\t\theader_up Sakala-Edge-Hold navigation\n"
                ))
                .count(),
            1,
            "{rendered}"
        );
        assert_eq!(
            rendered[crawler..route]
                .matches(&handler_proxy(
                    "\t\t\t\theader_up Sakala-Edge-Hold crawler\n\
                     \t\t\t\theader_up Sakala-Edge-Peer {http.request.remote.host}\n"
                ))
                .count(),
            1,
            "{rendered}"
        );
        assert_eq!(rendered.matches("Sakala-Edge-Peer").count(), 1);
        assert_eq!(rendered.matches('{').count(), rendered.matches('}').count());
        // Apart from its matcher and header_up lines, the crawler block is
        // the navigation block.
        let as_navigation = rendered[crawler..route]
            .replace("@sakala_crawler_", "@sakala_hold_")
            .replace(
                "\theader_regexp User-Agent (?i)\\b(googlebot|bingbot)\\b\n",
                "\theader Sec-Fetch-Mode navigate\n",
            )
            .replace(
                "\t\t\t\theader_up Sakala-Edge-Hold crawler\n\
                 \t\t\t\theader_up Sakala-Edge-Peer {http.request.remote.host}\n",
                "\t\t\t\theader_up Sakala-Edge-Hold navigation\n",
            );
        assert_eq!(as_navigation, rendered[navigation..crawler]);
        // The route block is the one rendered without the hold.
        let plain = render(&table, None);
        assert!(rendered.ends_with(&plain[plain.find("@sakala_edge_").expect("route")..]));
    }

    #[test]
    fn custom_domain_sites_get_the_crawler_block_after_the_navigation_block() {
        let table = custom_table(json!([
            { "host": "contoh.net", "project_id": PROJECT_A, "upstreams": ["10.0.47.201:8180"] },
            { "host": "kosong.example.org", "project_id": PROJECT_A, "upstreams": [] },
        ]));

        let rendered = render_custom(table.custom_routes(), Some(&hold_with_crawlers()));

        let navigation = rendered.find("\t@sakala_hold {\n").expect("navigation");
        let crawler = rendered
            .find(
                "\t@sakala_crawler {\n\
                 \t\tmethod GET\n\
                 \t\theader_regexp User-Agent (?i)\\b(googlebot|bingbot)\\b\n\
                 \t}\n\
                 \thandle @sakala_crawler {\n",
            )
            .expect("crawler");
        let proxy = rendered
            .find("\n\treverse_proxy 10.0.47.201:8180\n}\n")
            .expect("site proxy");
        assert!(navigation < crawler && crawler < proxy, "{rendered}");
        assert!(rendered[crawler..proxy].contains(
            "\t\t\t\t\theader_up Sakala-Edge-Hold crawler\n\
             \t\t\t\t\theader_up Sakala-Edge-Peer {http.request.remote.host}\n"
        ));
        assert!(
            rendered[navigation..crawler]
                .contains("\t\t\t\t\theader_up Sakala-Edge-Hold navigation\n")
        );
        // A site without a node is never held.
        assert!(rendered.ends_with(
            "kosong.example.org {\n\timport sakala_custom_domain_tls\n\timport sakala_not_found\n}\n"
        ));
    }

    #[test]
    fn with_crawlers_off_both_files_are_byte_identical_to_the_hold_before_crawlers() {
        let mut body: serde_json::Value = serde_json::from_slice(&body(
            json!([
                { "host": "blog.sakala.app", "project_id": PROJECT_A,
                  "upstreams": ["10.0.47.201:8180"] },
                { "host": "shop.sakala.app", "project_id": PROJECT_B,
                  "upstreams": ["10.0.47.202:8180", "[fd00::1]:8180"] },
            ]),
            0,
        ))
        .expect("json");
        body["custom_routes"] = json!([
            { "host": "contoh.net", "project_id": PROJECT_A, "upstreams": ["10.0.47.201:8180"] },
        ]);
        let table = policy()
            .parse(&serde_json::to_vec(&body).expect("json"))
            .expect("valid");

        let routes = render(&table, Some(&hold()));
        let custom = render_custom(table.custom_routes(), Some(&hold()));

        // Nothing of the crawler block, nor the kind header of the
        // navigation block, is in either file.
        for file in [&routes, &custom] {
            for absent in [
                "crawler",
                "Sakala-Edge-",
                "header_up",
                "header_regexp",
                "User-Agent",
            ] {
                assert!(!file.contains(absent), "{absent} in\n{file}");
            }
        }
        // And the files are the crawler files minus exactly those lines.
        let without_crawlers = |file: String| {
            // Drops each block opened by a crawler line, by counting braces,
            // and every header_up line.
            let mut kept = Vec::new();
            let mut depth = 0_usize;
            for line in file.split_inclusive('\n') {
                let trimmed = line.trim_start_matches('\t');
                if depth == 0 && trimmed.contains("@sakala_crawler") {
                    depth = line.matches('{').count();
                } else if depth > 0 {
                    depth = depth + line.matches('{').count() - line.matches('}').count();
                } else if !trimmed.starts_with("header_up ") {
                    kept.push(line);
                }
            }
            kept.concat()
        };
        assert_eq!(
            without_crawlers(render(&table, Some(&hold_with_crawlers()))),
            routes
        );
        assert_eq!(
            without_crawlers(render_custom(
                table.custom_routes(),
                Some(&hold_with_crawlers())
            )),
            custom
        );
    }

    #[test]
    fn the_crawler_pattern_names_every_crawler() {
        assert_eq!(crawler_pattern(), "(?i)\\b(googlebot|bingbot)\\b");
    }

    #[test]
    fn durations_use_caddyfile_units() {
        assert_eq!(caddy_duration(Duration::from_secs(5)), "5s");
        assert_eq!(caddy_duration(Duration::from_millis(250)), "250ms");
        assert_eq!(caddy_duration(Duration::from_millis(1_500)), "1500ms");
    }
}

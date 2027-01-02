const BLOCKED: &[&str] = &[
    "host",
    "content-length",
    "connection",
    "keep-alive",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "http2-settings",
    "forwarded",
    "via",
    "x-real-ip",
    "x-original-url",
    "x-original-host",
    "x-rewrite-url",
    "x-host",
    "x-http-host-override",
    "x-fastmock-body-base64",
    "x-fastmock-sealed-authorization",
    HOPS_HEADER,
];

const BLOCKED_PREFIXES: &[&str] = &["proxy-", "x-forwarded-", "x-envoy-", ":"];

/// Headers that FastMock never sets on outbound requests (callbacks, proxied requests, contract
/// tests) from user input: they select the virtual host or upstream, change message framing, or are
/// hop-by-hop.
pub fn blocked_outbound_header(name: &str) -> bool {
    let n = name.trim().to_ascii_lowercase();
    BLOCKED.contains(&n.as_str()) || BLOCKED_PREFIXES.iter().any(|p| n.starts_with(p))
}

pub fn blocked_reason(name: &str) -> String {
    format!(
        "header {name} cannot be set on outbound requests: it selects the target host or changes message framing"
    )
}

/// The hop counter FastMock sets on the requests it sends on behalf of stubs (proxied requests and
/// callbacks): the number of FastMock hops the request went through.
pub const HOPS_HEADER: &str = "x-fastmock-proxy-hops";

/// Hops a request may already have made: a request with this many is neither proxied again nor allowed
/// to schedule callbacks, which ends loops between FastMock instances and loops of a stub onto itself.
pub const MAX_HOPS: u32 = 3;

/// The hop count of a request from the value of [`HOPS_HEADER`] (unparsable values count as the maximum).
pub fn hops_from(value: Option<&str>) -> u32 {
    match value {
        None => 0,
        Some(v) => v.trim().parse::<u32>().unwrap_or(MAX_HOPS),
    }
}

/// True when the scheme, host or port of a URL template can come from a template expression, so the
/// destination depends on the request: the static text before the first `{{` must hold the whole
/// authority, ended by `/`, `?` or `#`. URL parsers also skip extra slashes and take `\` for a slash, so
/// an empty authority or one with such characters counts as templated.
pub fn host_is_templated(template: &str) -> bool {
    let Some(i) = template.find("{{") else {
        return false;
    };
    match template[..i].split_once("://") {
        Some((_, rest)) => match rest.find(['/', '?', '#']) {
            Some(0) | None => true,
            Some(end) => rest[..end]
                .chars()
                .any(|c| c == '\\' || c.is_whitespace() || c.is_control()),
        },
        None => true,
    }
}

/// True when `rendered` goes to another place than the static text of its template names, read by the same
/// URL parser that the HTTP client uses.
pub fn destination_moved(template: &str, rendered: &str) -> bool {
    let Some(i) = template.find("{{") else {
        return false;
    };
    let place = |url: &str| {
        let u = url::Url::parse(url).ok()?;
        Some((
            u.scheme().to_string(),
            u.host_str()?.to_string(),
            u.port_or_known_default(),
        ))
    };
    let named = place(&template[..i]);
    named.is_none() || named != place(rendered)
}

/// Whether a base URL names its scheme and host itself: `http(s)://` and a non-empty authority.
pub fn http_base_url(url: &str) -> bool {
    let Some(rest) = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
    else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    !authority.is_empty()
        && !authority.starts_with(':')
        && !authority
            .chars()
            .any(|c| c == '\\' || c.is_whitespace() || c.is_control())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routing_and_framing_headers_are_blocked() {
        for h in [
            "Host",
            " host",
            "Content-Length",
            "Transfer-Encoding",
            "Connection",
            "Keep-Alive",
            "TE",
            "Trailer",
            "Upgrade",
            "Proxy-Authorization",
            "proxy-connection",
            "X-Forwarded-Host",
            "x-forwarded-for",
            "Forwarded",
            "X-Original-URL",
            "x-envoy-upstream-alt-stat-name",
            "X-FastMock-Body-Base64",
            "x-fastmock-sealed-authorization",
            "X-FastMock-Proxy-Hops",
        ] {
            assert!(blocked_outbound_header(h), "{h}");
        }
        for h in [
            "authorization",
            "content-type",
            "x-request-id",
            "x-hostname",
            "accept",
        ] {
            assert!(!blocked_outbound_header(h), "{h}");
        }
    }

    #[test]
    fn templated_hosts_are_detected() {
        for t in [
            "{{request.json.callbackUrl}}",
            "http://{{request.headers.x-host}}/cb",
            "https://hooks.example.com{{request.path}}",
            "https://hooks.example.com:{{request.query.port}}/cb",
            "https://hooks.example.com\\{{request.path}}",
            "{{#if x}}http://a/{{/if}}",
            "http:///{{request.query.h}}/cb",
            "http://?{{request.query.h}}",
            "http://\\{{request.query.h}}/cb",
            "https://hooks.example.com\\@{{request.query.h}}/cb",
            "https://hooks.example.com\\x/{{request.path}}",
            "http://\t/{{request.query.h}}",
            "http:/{{request.query.h}}/cb",
        ] {
            assert!(host_is_templated(t), "{t}");
        }
        for t in [
            "https://hooks.example.com/cb",
            "https://hooks.example.com/{{request.path}}",
            "https://hooks.example.com:8443/cb?id={{request.query.id}}",
            "http://hooks.example.com#{{x}}",
        ] {
            assert!(!host_is_templated(t), "{t}");
        }
    }

    #[test]
    fn a_rendered_url_goes_where_its_template_says() {
        let t = "https://hooks.example.com/{{request.query.p}}";
        for p in ["x", "/other.example.com", "..//a@b", "?q#f", "\\x"] {
            let url = t.replace("{{request.query.p}}", p);
            assert!(!destination_moved(t, &url), "{url}");
        }
        assert!(!destination_moved("http://10.0.0.1:8080/a", "anything"));
        assert!(destination_moved(t, "https://other.example.com/x"));
        assert!(destination_moved(t, "https://hooks.example.com:8443/x"));
        assert!(destination_moved("http:///{{h}}/a", "http:///127.0.0.1/a"));
        assert!(destination_moved("http://{{h}}/a", "http://127.0.0.1/a"));
    }

    #[test]
    fn base_urls_name_a_host() {
        for ok in [
            "http://a",
            "https://a.example.com:8443/x",
            "http://[::1]:80",
        ] {
            assert!(http_base_url(ok), "{ok}");
        }
        for bad in [
            "http://",
            "http:///a",
            "http://?a",
            "http:// a",
            "http://:80",
            "ftp://a",
            "http:/a",
        ] {
            assert!(!http_base_url(bad), "{bad}");
        }
    }

    #[test]
    fn hop_values() {
        assert_eq!(hops_from(None), 0);
        assert_eq!(hops_from(Some(" 2 ")), 2);
        assert_eq!(hops_from(Some("x")), MAX_HOPS);
        assert_eq!(hops_from(Some("-1")), MAX_HOPS);
    }
}

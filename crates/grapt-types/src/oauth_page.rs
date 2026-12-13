//! Branded static HTML response for localhost OAuth browser callbacks.
//!
//! No request parameter, authorization code, state, issuer, or error detail is
//! ever interpolated into the rendered response.

const LOGO_SVG: &str = include_str!("../../../assets/brand/grapt-logo-on-dark.svg");
const FAVICON_SVG: &str = include_str!("../../../assets/brand/grapt-favicon.svg");

const STYLESHEET: &str = "\
:root{--bg:#0e0c10;--card:#141116;--border:#2b2530;--text:#e8e3ea;--muted:#a398a8;\
--wordmark:#ffffff;--ok:#7fd49a;--ok-bg:rgba(127,212,154,.12);--err:#f08a8a;\
--err-bg:rgba(240,138,138,.12);--accent:#ff49ae}\
@media(prefers-color-scheme:light){\
:root{--bg:#faf8fb;--card:#ffffff;--border:#dfd8e3;--text:#221c25;--muted:#6e6573;\
--wordmark:#1a151d;--ok:#1f7a3f;--ok-bg:rgba(31,122,63,.10);--err:#b42d2d;\
--err-bg:rgba(180,45,45,.10);--accent:#e0157f}}\
*{box-sizing:border-box}\
html,body{margin:0;min-height:100%;background:var(--bg);color:var(--text);\
font-family:ui-sans-serif,system-ui,-apple-system,Segoe UI,Roboto,Helvetica,Arial,sans-serif}\
body{display:flex;align-items:center;justify-content:center;padding:24px}\
main{width:100%;max-width:460px;background:var(--card);border:1px solid var(--border);\
border-radius:16px;padding:40px 36px 34px;text-align:center;\
box-shadow:0 20px 50px rgba(0,0,0,.28)}\
.logo{display:inline-flex;justify-content:center;width:100%;margin-bottom:10px}\
.logo svg{width:190px;height:auto;display:block}\
.logo path[fill=\"#FFFFFF\"]{fill:var(--wordmark)}\
.tagline{margin:0 0 28px;font-size:13px;letter-spacing:.01em;color:var(--muted)}\
.badge{display:inline-flex;align-items:center;gap:8px;padding:6px 14px;\
border-radius:999px;font-size:13px;font-weight:600;margin-bottom:16px}\
.badge-ok{color:var(--ok);background:var(--ok-bg)}\
.badge-err{color:var(--err);background:var(--err-bg)}\
.dot{width:8px;height:8px;border-radius:50%;background:currentColor}\
h1{margin:0 0 10px;font-size:20px;font-weight:600;letter-spacing:-.01em}\
p.msg{margin:0;font-size:14px;line-height:1.55;color:var(--muted)}\
.hint{margin:24px 0 0;padding-top:18px;border-top:1px solid var(--border);\
font-size:12px;color:var(--muted)}";

/// The static SVG favicon as an inline `data:` URI.
fn favicon_data_uri() -> String {
    svg_data_uri(FAVICON_SVG.trim())
}

/// Percent-encode `svg` into a `data:` URI that is safe inside a
/// double-quoted HTML attribute: only bytes that mean nothing to HTML or to
/// the URI pass through, and every other byte, including each UTF-8 byte of
/// a non-ASCII character, is encoded.
fn svg_data_uri(svg: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::from("data:image/svg+xml,");
    for byte in svg.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~!$'()*+,;=:/@?".contains(&byte) {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// Render the static branded HTML document for an OAuth loopback callback.
pub fn html_document(accepted: bool) -> String {
    let (title, badge_class, badge_label, heading, message, hint) = if accepted {
        (
            "Grapt — Authorization complete",
            "badge-ok",
            "Connected",
            "Authorization complete",
            "You can close this tab and return to your terminal.",
            "Grapt received your sign-in confirmation over localhost.",
        )
    } else {
        (
            "Grapt — Sign-in did not complete",
            "badge-err",
            "Not completed",
            "Authorization could not be accepted",
            "Return to your terminal and start sign-in again.",
            "This callback link was invalid, expired, or did not match an active request.",
        )
    };
    let favicon = favicon_data_uri();
    format!(
        "<!DOCTYPE html><html lang=\"en\"><head>\
<meta charset=\"utf-8\">\
<meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
<title>{title}</title>\
<link rel=\"icon\" type=\"image/svg+xml\" href=\"{favicon}\">\
<style>{STYLESHEET}</style>\
</head><body><main>\
<div class=\"logo\">{logo}</div>\
<p class=\"tagline\">The systems-grade coding agent harness</p>\
<div class=\"badge {badge_class}\"><span class=\"dot\" aria-hidden=\"true\"></span>{badge_label}</div>\
<h1>{heading}</h1>\
<p class=\"msg\">{message}</p>\
<p class=\"hint\">{hint}</p>\
</main></body></html>",
        logo = LOGO_SVG.trim(),
    )
}

/// Build the complete HTTP/1.1 response for an OAuth loopback callback.
///
/// Sets strict static-content security headers (`Cache-Control: no-store`,
/// `Referrer-Policy: no-referrer`, `X-Content-Type-Options: nosniff`, and a
/// script-free `Content-Security-Policy`).
pub fn http_response(accepted: bool) -> String {
    let status = if accepted {
        "200 OK"
    } else {
        "400 Bad Request"
    };
    let body = html_document(accepted);
    format!(
        "HTTP/1.1 {status}\r\n\
Content-Type: text/html; charset=utf-8\r\n\
Content-Length: {}\r\n\
Connection: close\r\n\
Cache-Control: no-store\r\n\
Referrer-Policy: no-referrer\r\n\
Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; img-src data:; frame-ancestors 'none'\r\n\
X-Content-Type-Options: nosniff\r\n\r\n\
{body}",
        body.len()
    )
}

#[cfg(test)]
#[test]
fn the_favicon_uri_keeps_every_byte_and_cannot_leave_its_attribute() {
    let encoded = "data:image/svg+xml,%3Ca%20b=%22%23%22%20c='d'%3E%26%25%20%C3%A9%0A";
    assert_eq!(svg_data_uri("<a b=\"#\" c='d'>&% \u{e9}\n"), encoded);
}

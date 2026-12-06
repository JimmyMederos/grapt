//! The published AWS SigV4 test suite, checked stage by stage.
use super::{canonical, sign, signature, string_to_sign, Key, Message, Options, Scope};
use crate::aws::time::parse_rfc3339;
use std::path::{Path, PathBuf};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const SINGLE_ENCODING_VECTOR: &str = "get-space-normalized";
const SECRET: &str = "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY";

/// Every stage of one signing, each checkable on its own.
struct Stages {
    canonical_request: String,
    string_to_sign: String,
    signature: String,
    headers: Vec<(&'static str, String)>,
}

fn stages(key: Key<'_>, scope: Scope<'_>, message: Message<'_>, options: Options) -> Stages {
    let canonical = canonical(key, scope, message, options);
    let string_to_sign = string_to_sign(&canonical, scope);
    Stages {
        signature: signature(key, &canonical, scope, &string_to_sign),
        canonical_request: canonical.request,
        string_to_sign,
        headers: sign(key, scope, message, options),
    }
}

struct Case {
    access_key_id: String,
    secret_access_key: String,
    session_token: Option<String>,
    region: String,
    service: String,
    unix_seconds: i64,
    normalize: bool,
    sign_body: bool,
}

struct Request {
    method: String,
    path: String,
    query: Option<String>,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

fn suite() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/aws-sigv4")
}

fn case(directory: &Path) -> Result<Case, Box<dyn std::error::Error>> {
    let context: serde_json::Value =
        serde_json::from_slice(&std::fs::read(directory.join("context.json"))?)?;
    let text = |pointer: &str| -> Result<String, Box<dyn std::error::Error>> {
        Ok(context
            .pointer(pointer)
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| format!("{pointer} missing"))?
            .to_owned())
    };
    Ok(Case {
        access_key_id: text("/credentials/access_key_id")?,
        secret_access_key: text("/credentials/secret_access_key")?,
        session_token: context
            .pointer("/credentials/token")
            .and_then(serde_json::Value::as_str)
            .filter(|_| context["omit_session_token"] != serde_json::Value::Bool(true))
            .map(str::to_owned),
        region: text("/region")?,
        service: text("/service")?,
        unix_seconds: parse_rfc3339(&text("/timestamp")?).ok_or("timestamp")?,
        normalize: context["normalize"].as_bool().ok_or("normalize")?,
        sign_body: context["sign_body"].as_bool().ok_or("sign_body")?,
    })
}

/// Raw HTTP/1.1 as the suite writes it; folded header lines join with a space.
fn request(directory: &Path) -> Result<Request, Box<dyn std::error::Error>> {
    let raw = std::fs::read(directory.join("request.txt"))?;
    let split = raw
        .windows(2)
        .position(|pair| pair == b"\n\n")
        .map_or((raw.as_slice(), &[][..]), |at| (&raw[..at], &raw[at + 2..]));
    let head = std::str::from_utf8(split.0)?;
    let mut lines = head.lines();
    let start = lines.next().ok_or("request line")?;
    let (method, target) = start.split_once(' ').ok_or("method")?;
    let target = target.strip_suffix(" HTTP/1.1").ok_or("version")?;
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, Some(query.to_owned())),
        None => (target, None),
    };
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in lines {
        if line.starts_with([' ', '\t']) {
            let last = headers.last_mut().ok_or("continuation without header")?;
            last.1.push(' ');
            last.1.push_str(line.trim_matches([' ', '\t']));
            continue;
        }
        let (name, value) = line.split_once(':').ok_or("header")?;
        headers.push((name.to_owned(), value.to_owned()));
    }
    Ok(Request {
        method: method.to_owned(),
        path: path.to_owned(),
        query,
        headers,
        body: split.1.to_vec(),
    })
}

fn signed(case: &Case, request: &Request) -> Stages {
    let headers: Vec<(&str, &str)> = request
        .headers
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    stages(
        Key {
            access_key_id: &case.access_key_id,
            secret_access_key: &case.secret_access_key,
            session_token: case.session_token.as_deref(),
        },
        Scope {
            region: &case.region,
            service: &case.service,
            unix_seconds: case.unix_seconds,
        },
        Message {
            method: &request.method,
            authority: "unused.example",
            path: &request.path,
            query: request.query.as_deref(),
            headers: &headers,
            body: &request.body,
        },
        Options {
            normalize_path: case.normalize,
            content_sha256_header: case.sign_body,
        },
    )
}

fn expected(directory: &Path, name: &str) -> Result<String, Box<dyn std::error::Error>> {
    Ok(std::fs::read_to_string(directory.join(name))?)
}

/// The signed request's `Authorization` line, as the suite prints it.
fn authorization(directory: &Path) -> Result<String, Box<dyn std::error::Error>> {
    let signed = expected(directory, "header-signed-request.txt")?;
    let line = signed
        .lines()
        .find_map(|line| line.strip_prefix("Authorization:"))
        .ok_or("authorization line")?;
    Ok(line.trim_start().to_owned())
}

#[test]
fn every_published_header_signing_vector_matches_byte_for_byte() -> TestResult {
    let mut checked = 0;
    let mut directories: Vec<PathBuf> = std::fs::read_dir(suite())?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<_, _>>()?;
    directories.sort();
    for directory in directories {
        // The legacy vectors carry no context; one vector assumes S3's single
        // path encoding, which non-S3 services such as Bedrock never use.
        if !directory.join("context.json").is_file() || directory.ends_with(SINGLE_ENCODING_VECTOR)
        {
            continue;
        }
        let name = directory.display().to_string();
        let case = case(&directory)?;
        let request = request(&directory)?;
        let signature = signed(&case, &request);
        assert_eq!(
            signature.canonical_request,
            expected(&directory, "header-canonical-request.txt")?,
            "{name}: canonical request"
        );
        assert_eq!(
            signature.string_to_sign,
            expected(&directory, "header-string-to-sign.txt")?,
            "{name}: string to sign"
        );
        assert_eq!(
            signature.signature,
            expected(&directory, "header-signature.txt")?.trim(),
            "{name}: signature"
        );
        let header = |wanted: &str| {
            signature
                .headers
                .iter()
                .find(|(header, _)| *header == wanted)
                .map(|(_, value)| value.clone())
        };
        assert_eq!(
            header("authorization"),
            Some(authorization(&directory)?),
            "{name}: authorization"
        );
        assert_eq!(
            header("x-amz-security-token"),
            case.session_token.clone(),
            "{name}: session token header"
        );
        assert_eq!(
            header("x-amz-content-sha256").is_some(),
            case.sign_body,
            "{name}: payload hash header"
        );
        checked += 1;
    }
    // Every v4 vector that carries a context; a lost fixture must not pass quietly.
    assert_eq!(checked, 37);
    Ok(())
}

/// The two legacy vectors carry no context file; their scope is fixed here.
#[test]
fn already_encoded_paths_are_encoded_a_second_time() -> TestResult {
    let unix_seconds = parse_rfc3339("2021-05-11T15:40:45Z").ok_or("timestamp")?;
    for (vector, region, service, signature) in [
        (
            "double-url-encode",
            "us-east-2",
            "lambda",
            Some("4b93abbcc68be32bd64c18e2c71150660ab4c29bbd6c32a383a7517a88fc1804"),
        ),
        ("double-encode-path", "us-east-1", "service", None),
    ] {
        let directory = suite().join(vector);
        let mut request = request(&directory)?;
        // The signing time, not the request's stale `X-Amz-Date`, is what is signed.
        request
            .headers
            .retain(|(name, _)| !name.eq_ignore_ascii_case("x-amz-date"));
        let case = Case {
            access_key_id: "AKIDEXAMPLE".into(),
            secret_access_key: SECRET.into(),
            session_token: None,
            region: region.into(),
            service: service.into(),
            unix_seconds,
            normalize: true,
            sign_body: false,
        };
        let signed = signed(&case, &request);
        assert_eq!(
            signed.canonical_request,
            expected(&directory, "header-canonical-request.txt")?,
            "{vector}"
        );
        if let Some(signature) = signature {
            assert_eq!(signed.signature, signature, "{vector}");
            assert_eq!(
                signed.string_to_sign,
                expected(&directory, "header-string-to-sign.txt")?.trim_end(),
                "{vector}"
            );
        }
    }
    Ok(())
}

#[test]
fn a_missing_host_header_is_taken_from_the_authority() {
    let signature = stages(
        Key {
            access_key_id: "AKIDEXAMPLE",
            secret_access_key: SECRET,
            session_token: None,
        },
        Scope {
            region: "us-east-1",
            service: "bedrock",
            unix_seconds: 1_440_938_160,
        },
        Message {
            method: "POST",
            authority: "bedrock-runtime.us-east-1.amazonaws.com",
            path: "/model/anthropic.claude-v2%3A1/converse",
            query: None,
            headers: &[
                ("content-type", "application/json"),
                ("user-agent", "rewritten-in-transit"),
            ],
            body: b"{}",
        },
        Options {
            normalize_path: true,
            content_sha256_header: false,
        },
    );
    let lines: Vec<&str> = signature.canonical_request.lines().collect();
    assert_eq!(
        lines.get(1),
        Some(&"/model/anthropic.claude-v2%253A1/converse")
    );
    assert!(lines.contains(&"host:bedrock-runtime.us-east-1.amazonaws.com"));
    assert!(lines.contains(&"content-type;host;x-amz-date"));
    assert!(!signature.canonical_request.contains("user-agent"));
}

#[test]
fn rfc3339_instants_round_trip_through_the_calendar() {
    assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
    assert_eq!(parse_rfc3339("2015-08-30T12:36:00Z"), Some(1_440_938_160));
    assert_eq!(
        parse_rfc3339("2015-08-30T12:36:00.123Z"),
        Some(1_440_938_160)
    );
    assert_eq!(
        parse_rfc3339("2015-08-30T14:36:00+02:00"),
        Some(1_440_938_160)
    );
    assert_eq!(parse_rfc3339("2024-02-29T00:00:00Z"), Some(1_709_164_800));
    assert_eq!(
        crate::aws::time::amz_date(1_709_164_800),
        "20240229T000000Z"
    );
    for invalid in [
        "2023-02-29T00:00:00Z",
        "2015-08-30 12:36:00Z",
        "2015-08-30T12:36:00",
        "+015-08-30T12:36:00Z",
        "2015-08-30T12:36:00.Z",
    ] {
        assert_eq!(parse_rfc3339(invalid), None, "{invalid}");
    }
}

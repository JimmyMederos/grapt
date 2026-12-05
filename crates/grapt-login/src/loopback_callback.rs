// Copyright 2025 OpenAI
// Licensed under the Apache License, Version 2.0.
// Modified by Grapt: reuse its bounded callback HTTP admission from
// crates/grapt-mcp/src/client/oauth/callback.rs; retain the OpenAI attribution.
//! One browser authorization's callback on an owned loopback listener. It
//! admits only a bounded GET on its exact path and Host, carrying the nonce it
//! was opened with; no received URL or provider text is echoed.
use std::time::Duration;

use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use zeroize::Zeroizing;

/// Why a callback produced no authorization code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CallbackError {
    /// The listener stopped accepting connections.
    Listener,
    /// The browser returned the authorization's own refusal.
    Refused,
    /// Too many unusable requests arrived before a valid one.
    Exhausted,
    /// No valid callback arrived in time.
    TimedOut,
}

/// Where a callback carries the nonce that binds it to its authorization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Binding {
    /// A `state` query parameter on the exact path.
    Query,
    /// The last path segment, `<path>/<nonce>`, for providers that return no
    /// state when access is denied.
    Path,
}

pub(crate) struct LoopbackCallback {
    listener: TcpListener,
    port: u16,
    path: &'static str,
    nonce: Zeroizing<String>,
    binding: Binding,
}

impl LoopbackCallback {
    /// Serve `path` on `listener`, which must be bound to IPv4 loopback.
    /// `nonce` must be URL-safe; `binding` says where callbacks carry it.
    pub(crate) fn new(
        listener: TcpListener,
        path: &'static str,
        nonce: Zeroizing<String>,
        binding: Binding,
    ) -> Option<Self> {
        let address = listener.local_addr().ok()?;
        (address.ip().is_loopback() && address.is_ipv4()).then(|| Self {
            port: address.port(),
            listener,
            path,
            nonce,
            binding,
        })
    }

    /// The redirect the authorization sends the browser to.
    pub(crate) fn redirect(&self) -> String {
        match self.binding {
            Binding::Query => format!("http://127.0.0.1:{}{}", self.port, self.path),
            Binding::Path => format!(
                "http://127.0.0.1:{}{}/{}",
                self.port,
                self.path,
                self.nonce.as_str()
            ),
        }
    }

    /// The nonce a [`Binding::Query`] authorization sends as its `state`.
    pub(crate) fn state(&self) -> &str {
        &self.nonce
    }

    /// Wait up to `allowance` for the authorization's code.
    pub(crate) async fn code(
        &self,
        allowance: Duration,
    ) -> Result<Zeroizing<String>, CallbackError> {
        tokio::time::timeout(allowance, async {
            for _ in 0..32 {
                let (mut socket, peer) = self
                    .listener
                    .accept()
                    .await
                    .map_err(|_| CallbackError::Listener)?;
                if !peer.ip().is_loopback() {
                    continue;
                }
                let target =
                    tokio::time::timeout(Duration::from_secs(1), request(&mut socket, self.port))
                        .await;
                let Ok(Some(target)) = target else {
                    respond(&mut socket, false).await;
                    continue;
                };
                match self.accept(&target) {
                    Ok(Some(code)) => {
                        respond(&mut socket, true).await;
                        return Ok(code);
                    }
                    Ok(None) => respond(&mut socket, false).await,
                    Err(error) => {
                        respond(&mut socket, false).await;
                        return Err(error);
                    }
                }
            }
            Err(CallbackError::Exhausted)
        })
        .await
        .map_err(|_| CallbackError::TimedOut)?
    }

    /// The code `target` carries, if it is this authorization's callback.
    fn accept(&self, target: &str) -> Result<Option<Zeroizing<String>>, CallbackError> {
        if target.len() > 8192 {
            return Ok(None);
        }
        let Ok(url) = reqwest::Url::parse(&format!("http://127.0.0.1:{}{target}", self.port))
        else {
            return Ok(None);
        };
        let bound = match self.binding {
            Binding::Query => url.path() == self.path,
            Binding::Path => url
                .path()
                .strip_prefix(self.path)
                .and_then(|rest| rest.strip_prefix('/'))
                .is_some_and(|nonce| self.matches(nonce)),
        };
        if !bound || url.fragment().is_some() {
            return Ok(None);
        }
        let mut state = None;
        let mut code = None;
        let mut error = None;
        for (index, (name, value)) in url.query_pairs().enumerate() {
            if index >= 32 {
                return Ok(None);
            }
            let slot = match name.as_ref() {
                "state" => &mut state,
                "code" => &mut code,
                "error" => &mut error,
                _ => continue,
            };
            if value.len() > 4096 || slot.replace(Zeroizing::new(value.into_owned())).is_some() {
                return Ok(None);
            }
        }
        if self.binding == Binding::Query && !state.is_some_and(|state| self.matches(&state)) {
            return Ok(None);
        }
        if error.is_some() {
            return Err(CallbackError::Refused);
        }
        Ok(code.filter(|code| !code.is_empty()))
    }

    fn matches(&self, nonce: &str) -> bool {
        nonce.as_bytes().ct_eq(self.nonce.as_bytes()).unwrap_u8() == 1
    }
}

async fn request(socket: &mut TcpStream, port: u16) -> Option<String> {
    let mut bytes = Vec::with_capacity(1024);
    loop {
        let mut chunk = [0; 1024];
        let count = socket.read(&mut chunk).await.ok()?;
        if count == 0 || bytes.len() + count > 16 * 1024 {
            return None;
        }
        bytes.extend_from_slice(&chunk[..count]);
        if let Some(end) = bytes.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
            if end + 4 != bytes.len() {
                return None;
            }
            break;
        }
    }
    let head = std::str::from_utf8(&bytes).ok()?;
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split(' ');
    if first.next()? != "GET" {
        return None;
    }
    let target = first.next()?;
    if !target.starts_with('/')
        || target.starts_with("//")
        || target.chars().any(char::is_control)
        || !matches!(first.next()?, "HTTP/1.0" | "HTTP/1.1")
        || first.next().is_some()
    {
        return None;
    }
    let mut host = None;
    for (index, line) in lines.take_while(|line| !line.is_empty()).enumerate() {
        if index >= 64 || line.starts_with([' ', '\t']) {
            return None;
        }
        let (name, value) = line.split_once(':')?;
        if name.is_empty()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            || value.chars().any(char::is_control)
        {
            return None;
        }
        if name.eq_ignore_ascii_case("host") && host.replace(value.trim()).is_some() {
            return None;
        }
        if name.eq_ignore_ascii_case("content-length")
            || name.eq_ignore_ascii_case("transfer-encoding")
        {
            return None;
        }
    }
    if host != Some(format!("127.0.0.1:{port}").as_str()) {
        return None;
    }
    Some(target.to_owned())
}

async fn respond(socket: &mut TcpStream, accepted: bool) {
    let (status, body) = if accepted {
        ("200 OK", "Authorization received. Return to Grapt.")
    } else {
        (
            "400 Bad Request",
            "Grapt could not accept this authorization callback.",
        )
    };
    let response = format!("HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\nContent-Security-Policy: default-src 'none'; frame-ancestors 'none'\r\nX-Content-Type-Options: nosniff\r\n\r\n{body}", body.len());
    let _ = tokio::time::timeout(
        Duration::from_millis(500),
        socket.write_all(response.as_bytes()),
    )
    .await;
}

#[cfg(test)]
mod tests;

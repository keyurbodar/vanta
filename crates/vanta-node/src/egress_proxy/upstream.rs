use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use hyper::header::HeaderValue;
use hyper::http::uri::Authority;
use std::fmt;
use std::net::IpAddr;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use vanta_proto::{ErrorCode, VantaError};

const MAX_ANSWER: usize = 16 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scheme {
    Http,
    Socks5,
}

#[derive(Clone)]
pub struct UpstreamProxy {
    scheme: Scheme,

    authority: String,

    credentials: Option<(Vec<u8>, Vec<u8>)>,
}

impl fmt::Debug for UpstreamProxy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.redacted())
    }
}

fn percent_decoded(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while let Some(&byte) = bytes.get(at) {
        let escape = text.get(at + 1..at + 3).filter(|_| byte == b'%');
        match escape.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
            Some(escaped) => {
                decoded.push(escaped);
                at += 3;
            }
            None => {
                decoded.push(byte);
                at += 1;
            }
        }
    }
    decoded
}

fn refused(detail: impl Into<String>) -> VantaError {
    VantaError::with_detail(
        ErrorCode::TransportFailed,
        "the session's proxy did not make the connection",
        detail,
    )
}

fn broken(error: std::io::Error) -> VantaError {
    refused(error.to_string())
}

impl UpstreamProxy {
    pub fn parse(url: &str) -> Result<Self, VantaError> {
        let invalid = |message| VantaError::new(ErrorCode::InvalidArgument, message);
        let malformed = || invalid("a proxy URL looks like http://user:password@host:port");
        let (scheme, rest) = url.split_once("://").ok_or_else(malformed)?;
        let (scheme, default_port) = match scheme.to_ascii_lowercase().as_str() {
            "http" => (Scheme::Http, 80),
            "socks5" | "socks5h" => (Scheme::Socks5, 1080),
            _ => return Err(invalid("a session's proxy must be http:// or socks5://")),
        };
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        let (credentials, host) = match rest.rsplit_once('@') {
            Some((credentials, host)) => (Some(credentials), host),
            None => (None, rest),
        };
        let parsed: Authority = host.parse().map_err(|_| malformed())?;

        let has_port = parsed.as_str() != parsed.host();
        if parsed.host().is_empty() || (has_port && parsed.port_u16().is_none()) {
            return Err(malformed());
        }
        let port = parsed.port_u16().unwrap_or(default_port);
        let credentials = credentials.map(|credentials| {
            let (user, password) = credentials.split_once(':').unwrap_or((credentials, ""));
            (percent_decoded(user), percent_decoded(password))
        });

        let too_long = |text: &Vec<u8>| text.len() > usize::from(u8::MAX);
        if scheme == Scheme::Socks5
            && credentials.as_ref().is_some_and(|(user, password)| {
                user.is_empty() || too_long(user) || too_long(password)
            })
        {
            return Err(invalid("these are no credentials for a SOCKS proxy"));
        }
        Ok(Self {
            scheme,
            authority: format!("{}:{port}", parsed.host()),
            credentials,
        })
    }

    pub fn redacted(&self) -> String {
        let scheme = match self.scheme {
            Scheme::Http => "http",
            Scheme::Socks5 => "socks5",
        };
        format!("{scheme}://{}", self.authority)
    }

    pub(crate) fn policy_url(&self) -> String {
        format!("http://{}/", self.authority)
    }

    pub(super) fn takes_requests(&self) -> bool {
        self.scheme == Scheme::Http
    }

    pub(super) fn authorization(&self) -> Result<Option<HeaderValue>, VantaError> {
        let Some((user, password)) = &self.credentials else {
            return Ok(None);
        };
        let pair = [user.as_slice(), b":", password.as_slice()].concat();
        let mut value = HeaderValue::from_str(&format!("Basic {}", BASE64.encode(pair)))
            .map_err(|_| refused("its credentials cannot be sent"))?;
        value.set_sensitive(true);
        Ok(Some(value))
    }

    pub(super) async fn open_tunnel(
        &self,
        stream: &mut TcpStream,
        target: &Authority,
        default_port: u16,
    ) -> Result<(), VantaError> {
        let port = target.port_u16().unwrap_or(default_port);
        match self.scheme {
            Scheme::Http => self.http_connect(stream, target.host(), port).await,
            Scheme::Socks5 => self.socks_connect(stream, target.host(), port).await,
        }
    }

    async fn http_connect(
        &self,
        stream: &mut TcpStream,
        host: &str,
        port: u16,
    ) -> Result<(), VantaError> {
        let mut request =
            format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n").into_bytes();
        if let Some(authorization) = self.authorization()? {
            request.extend_from_slice(b"Proxy-Authorization: ");
            request.extend_from_slice(authorization.as_bytes());
            request.extend_from_slice(b"\r\n");
        }
        request.extend_from_slice(b"\r\n");
        stream.write_all(&request).await.map_err(broken)?;

        let mut answer = Vec::new();
        while !answer.ends_with(b"\r\n\r\n") {
            if answer.len() >= MAX_ANSWER {
                return Err(refused("its answer is too long"));
            }
            answer.push(stream.read_u8().await.map_err(broken)?);
        }
        let answer = String::from_utf8_lossy(&answer);
        let status = answer.split_whitespace().nth(1).unwrap_or_default();
        if answer.starts_with("HTTP/1.") && status.len() == 3 && status.starts_with('2') {
            return Ok(());
        }

        Err(refused(match status.parse::<u16>() {
            Ok(status) => format!("it answered with status {status}"),
            Err(_) => "it did not answer in HTTP".to_owned(),
        }))
    }

    async fn socks_connect(
        &self,
        stream: &mut TcpStream,
        host: &str,
        port: u16,
    ) -> Result<(), VantaError> {
        const NO_AUTH: u8 = 0;
        const PASSWORD: u8 = 2;
        let hello: &[u8] = match self.credentials {
            Some(_) => &[5, 2, NO_AUTH, PASSWORD],
            None => &[5, 1, NO_AUTH],
        };
        stream.write_all(hello).await.map_err(broken)?;
        let mut choice = [0; 2];
        stream.read_exact(&mut choice).await.map_err(broken)?;
        let counted = |text: &[u8]| -> Result<Vec<u8>, VantaError> {
            let length = u8::try_from(text.len()).map_err(|_| refused("a name is too long"))?;
            Ok([&[length], text].concat())
        };
        match (choice, &self.credentials) {
            ([5, NO_AUTH], _) => {}
            ([5, PASSWORD], Some((user, password))) => {
                let login = [vec![1], counted(user)?, counted(password)?].concat();
                stream.write_all(&login).await.map_err(broken)?;
                stream.read_exact(&mut choice).await.map_err(broken)?;
                if choice[1] != 0 {
                    return Err(refused("it did not accept the credentials"));
                }
            }
            _ => return Err(refused("it wants a login this session does not have")),
        }

        let bare = host.trim_start_matches('[').trim_end_matches(']');
        let address = match bare.parse::<IpAddr>() {
            Ok(IpAddr::V4(ip)) => [&[1], &ip.octets()[..]].concat(),
            Ok(IpAddr::V6(ip)) => [&[4], &ip.octets()[..]].concat(),
            Err(_) => [vec![3], counted(bare.as_bytes())?].concat(),
        };
        let request = [&[5, 1, 0], &address[..], &port.to_be_bytes()].concat();
        stream.write_all(&request).await.map_err(broken)?;
        let mut answer = [0; 4];
        stream.read_exact(&mut answer).await.map_err(broken)?;
        if answer[0] != 5 || answer[1] != 0 {
            return Err(refused(format!(
                "it answered with SOCKS error {}",
                answer[1]
            )));
        }
        let bound = match answer[3] {
            1 => 4,
            4 => 16,
            3 => usize::from(stream.read_u8().await.map_err(broken)?),
            _ => return Err(refused("it did not answer in SOCKS")),
        };

        let mut unused = vec![0; bound + 2];
        stream.read_exact(&mut unused).await.map_err(broken)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_are_decoded_and_never_shown() {
        let proxy = UpstreamProxy::parse("http://us%40er:p%3Ass%@proxy.test:3128/").unwrap();
        let value = proxy.authorization().unwrap().unwrap();
        let expected = format!("Basic {}", BASE64.encode("us@er:p:ss%"));
        assert_eq!(value.to_str().unwrap(), expected);
        assert_eq!(proxy.redacted(), "http://proxy.test:3128");
        assert_eq!(format!("{proxy:?}"), "http://proxy.test:3128");
        assert_eq!(proxy.policy_url(), "http://proxy.test:3128/");

        let plain = UpstreamProxy::parse("socks5://[::1]").unwrap();
        assert_eq!(plain.redacted(), "socks5://[::1]:1080");
        assert!(plain.authorization().unwrap().is_none());

        for bad in [
            "u:hunter2@h:1",
            "https://u:hunter2@h:1",
            "http://u:hunter2@",
            "http://u:hunter2@h:99999",
            "http://u:hunter2@h:1/path",
            "http://u:hunter2@a b:1",
            "socks5://:hunter2@h:1",
        ] {
            let error = UpstreamProxy::parse(bad).unwrap_err();
            assert_eq!(error.code, ErrorCode::InvalidArgument, "{bad}");
            assert!(!format!("{error:?}").contains("hunter2"), "{error:?}");
        }
    }
}

//! Where snapshot objects come from. Callers check every byte, so a source only has to respect
//! the size limit and say whether trying again can help.
use anyhow::{Context, Result, ensure};
use hmac::{Hmac, Mac};
use reqwest::{
    Method, StatusCode, Url,
    blocking::{Client, Response},
    header::RETRY_AFTER,
};
use sha2::{Digest, Sha256};
use std::{
    fmt,
    io::Read,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Longest wait for response headers or for the next bytes of a body.
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// Longest time to send one object of at most 16 MiB and get the answer.
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(300);
/// Slowest average transfer, in bytes per second, once `IDLE_TIMEOUT` has passed.
const MIN_RATE: u64 = 16 * 1024;
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

pub(crate) trait Source: Sync {
    /// Read one object. Fail rather than return more than `limit` bytes.
    fn get(&self, name: &str, limit: u64) -> Result<Vec<u8>, FetchError>;

    /// When every request fails for good, so that waiting longer is of no use.
    fn deadline(&self) -> Option<Instant> {
        None
    }
}

#[derive(Debug)]
pub(crate) struct FetchError {
    pub(crate) message: String,
    pub(crate) retry: bool,
    /// The server said that there is no such object.
    pub(crate) missing: bool,
    /// A delay the server asked for.
    pub(crate) after: Option<Duration>,
}

impl FetchError {
    pub(crate) fn retry(message: impl fmt::Display) -> Self {
        Self {
            message: message.to_string(),
            retry: true,
            missing: false,
            after: None,
        }
    }

    pub(crate) fn fatal(message: impl fmt::Display) -> Self {
        Self {
            retry: false,
            ..Self::retry(message)
        }
    }
}

impl fmt::Display for FetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for FetchError {}

pub(crate) fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(name)) => name == "localhost",
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// A client that talks to the host of `url` only: a redirect is an answer, not an instruction.
/// A proxy from the environment is used, but never between this machine and itself.
pub(crate) fn client(url: &Url) -> Result<Client> {
    let mut builder = Client::builder();
    if is_loopback(url) {
        builder = builder.no_proxy();
    }
    Ok(builder
        .connect_timeout(CONNECT_TIMEOUT)
        // The blocking client applies this to each wait, not to the whole transfer.
        .timeout(IDLE_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("ethrex-clone")
        .build()?)
}

/// How long the next request may take if everything has to be over at `until`.
pub(crate) fn time_left(until: Option<Instant>) -> Result<Duration, FetchError> {
    let left = until.map_or(IDLE_TIMEOUT, |until| {
        until.saturating_duration_since(Instant::now())
    });
    if left.is_zero() {
        return Err(FetchError::fatal("out of time"));
    }
    Ok(left.min(IDLE_TIMEOUT))
}

/// Read a body, giving up on one that is too long or too slow.
pub(crate) fn read_body(response: Response, limit: u64) -> Result<Vec<u8>, FetchError> {
    read_body_until(response, limit, None)
}

pub(crate) fn read_body_until(
    mut response: Response,
    limit: u64,
    until: Option<Instant>,
) -> Result<Vec<u8>, FetchError> {
    if response.content_length().is_some_and(|len| len > limit) {
        return Err(FetchError::retry("response exceeds the expected size"));
    }
    let start = Instant::now();
    let mut body = Vec::with_capacity(response.content_length().unwrap_or(0) as usize);
    let mut buf = vec![0; 64 * 1024];
    loop {
        time_left(until)?;
        let n = response
            .read(&mut buf)
            .map_err(|err| FetchError::retry(format!("transfer failed: {err}")))?;
        if n == 0 {
            return Ok(body);
        }
        if (body.len() + n) as u64 > limit {
            return Err(FetchError::retry("response exceeds the expected size"));
        }
        body.extend_from_slice(&buf[..n]);
        let elapsed = start.elapsed();
        if elapsed > IDLE_TIMEOUT && (body.len() as u64) < MIN_RATE * elapsed.as_secs() {
            return Err(FetchError::retry("transfer too slow"));
        }
    }
}

/// Objects below a base URL: a static web host, a public bucket, or a private one read with S3
/// request signing.
pub(crate) struct HttpSource {
    client: Client,
    base: Url,
    credentials: Option<Credentials>,
    /// Nothing may take longer.
    until: Option<Instant>,
}

impl HttpSource {
    pub(crate) fn new(base: &str) -> Result<Self> {
        let url = Url::parse(base).context("invalid snapshot URL")?;
        ensure!(
            matches!(url.scheme(), "https" | "http")
                && url.has_host()
                && url.query().is_none()
                && url.fragment().is_none()
                && url.username().is_empty()
                && url.password().is_none(),
            "the snapshot URL must be a plain http or https address"
        );
        let credentials = Credentials::from_env()?;
        ensure!(
            credentials.is_none() || url.scheme() == "https" || is_loopback(&url),
            "refusing to use S3 credentials over plain http"
        );
        Ok(Self {
            client: client(&url)?,
            base: url,
            credentials,
            until: None,
        })
    }

    /// The same source, where every request fails for good at `until`.
    pub(crate) fn until(&self, until: Instant) -> Self {
        Self {
            client: self.client.clone(),
            base: self.base.clone(),
            credentials: self.credentials.clone(),
            until: Some(until),
        }
    }

    /// Read an object only to see how fast it comes. Reports what arrives.
    pub(crate) fn probe(
        &self,
        name: &str,
        arrived: &(dyn Fn(u64) + Sync),
    ) -> Result<(), FetchError> {
        let mut response = self.send(Method::GET, &self.url(name), &[], Vec::new())?;
        let mut buf = vec![0; 64 * 1024];
        while time_left(self.until).is_ok() {
            let n = response.read(&mut buf).map_err(FetchError::retry)?;
            if n == 0 {
                break;
            }
            arrived(n as u64);
        }
        Ok(())
    }

    pub(crate) fn base(&self) -> &Url {
        &self.base
    }

    pub(crate) fn has_credentials(&self) -> bool {
        self.credentials.is_some()
    }

    #[cfg(test)]
    pub(crate) fn for_tests(base: &str) -> Result<Self> {
        Ok(Self {
            credentials: Some(Credentials {
                access_key: "id".into(),
                secret_key: "secret".into(),
                session_token: None,
                region: "auto".into(),
            }),
            ..Self::new(base)?
        })
    }

    pub(crate) fn url(&self, name: &str) -> Url {
        let mut url = self.base.clone();
        url.set_path(&format!(
            "{}/{name}",
            self.base.path().trim_end_matches('/')
        ));
        url
    }

    /// Send one request, signed if there are credentials. Any answer but success is an error.
    pub(crate) fn send(
        &self,
        method: Method,
        url: &Url,
        headers: &[(&'static str, &str)],
        body: Vec<u8>,
    ) -> Result<Response, FetchError> {
        let mut request = self.client.request(method.clone(), url.clone());
        if self.until.is_some() {
            request = request.timeout(time_left(self.until)?);
        }
        if let Some(credentials) = &self.credentials {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(FetchError::fatal)?
                .as_secs();
            for (key, value) in credentials.sign(method.as_str(), url, &body, now) {
                request = request.header(key, value);
            }
        }
        for (key, value) in headers {
            request = request.header(*key, *value);
        }
        if method == Method::PUT {
            request = request.timeout(UPLOAD_TIMEOUT).body(body);
        }
        // Drop the address from errors. It can hold an account name.
        let response = request
            .send()
            .map_err(|err| FetchError::retry(err.without_url()))?;
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let temporary = status.is_server_error()
            || matches!(
                status,
                StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
            );
        Err(FetchError {
            message: format!("server answered {status}"),
            missing: status == StatusCode::NOT_FOUND,
            retry: temporary,
            after: response
                .headers()
                .get(RETRY_AFTER)
                .and_then(|value| value.to_str().ok()?.trim().parse().ok())
                .map(|secs| Duration::from_secs(secs).min(MAX_RETRY_AFTER)),
        })
    }
}

impl Source for HttpSource {
    fn get(&self, name: &str, limit: u64) -> Result<Vec<u8>, FetchError> {
        let response = self.send(Method::GET, &self.url(name), &[], Vec::new())?;
        if response.status() != StatusCode::OK {
            return Err(FetchError::fatal(format!(
                "server answered {}",
                response.status()
            )));
        }
        read_body_until(response, limit, self.until)
    }

    fn deadline(&self) -> Option<Instant> {
        self.until
    }
}

#[derive(Clone)]
struct Credentials {
    access_key: String,
    secret_key: String,
    session_token: Option<String>,
    region: String,
}

impl Credentials {
    fn from_env() -> Result<Option<Self>> {
        let var = |name: &str| match std::env::var(format!("ETHREX_CLONE_S3_{name}")) {
            Ok(value) if !value.trim().is_empty() => Ok(Some(value.trim().to_owned())),
            Ok(_) | Err(std::env::VarError::NotPresent) => Ok(None),
            Err(_) => anyhow::bail!("ETHREX_CLONE_S3_{name} is not valid text"),
        };
        let (access_key, secret_key) = (var("ACCESS_KEY_ID")?, var("SECRET_ACCESS_KEY")?);
        ensure!(
            access_key.is_some() == secret_key.is_some(),
            "set both ETHREX_CLONE_S3_ACCESS_KEY_ID and ETHREX_CLONE_S3_SECRET_ACCESS_KEY, or neither"
        );
        let Some((access_key, secret_key)) = access_key.zip(secret_key) else {
            return Ok(None);
        };
        Ok(Some(Self {
            access_key,
            secret_key,
            session_token: var("SESSION_TOKEN")?,
            region: var("REGION")?.unwrap_or_else(|| "auto".into()),
        }))
    }

    /// Headers for a request by AWS Signature Version 4. A query must have its parameters in order
    /// and encoded with [`encode`].
    fn sign(
        &self,
        method: &str,
        url: &Url,
        body: &[u8],
        unix_secs: u64,
    ) -> Vec<(&'static str, String)> {
        let host = match (url.host_str().unwrap_or_default(), url.port()) {
            (host, Some(port)) => format!("{host}:{port}"),
            (host, None) => host.to_owned(),
        };
        let time = timestamp(unix_secs);
        let mut headers = vec![
            ("host", host),
            ("x-amz-content-sha256", hex::encode(Sha256::digest(body))),
            ("x-amz-date", time.clone()),
        ];
        if let Some(token) = &self.session_token {
            headers.push(("x-amz-security-token", token.clone()));
        }
        let request = format!(
            "{method}\n{}\n{}",
            canonical_path(url.path()),
            url.query().unwrap_or_default()
        );
        let authorization = self.authorization(&request, &headers, &time);
        // The client writes `host` itself.
        headers.remove(0);
        headers.push(("authorization", authorization));
        headers
    }

    /// `request` is the method, path and query. `headers` must be sorted by name.
    fn authorization(
        &self,
        request: &str,
        headers: &[(&'static str, String)],
        time: &str,
    ) -> String {
        let body = headers
            .iter()
            .find(|(name, _)| *name == "x-amz-content-sha256")
            .map_or("", |(_, hash)| hash);
        let canonical: String = headers
            .iter()
            .map(|(name, value)| format!("{name}:{value}\n"))
            .collect();
        let names = headers.iter().map(|(name, _)| *name).collect::<Vec<_>>();
        let names = names.join(";");
        let request = format!("{request}\n{canonical}\n{names}\n{body}");
        let day = &time[..8];
        let scope = format!("{day}/{}/s3/aws4_request", self.region);
        let text = format!(
            "AWS4-HMAC-SHA256\n{time}\n{scope}\n{}",
            hex::encode(Sha256::digest(request))
        );
        let mut key = format!("AWS4{}", self.secret_key).into_bytes();
        for part in [day, &self.region, "s3", "aws4_request"] {
            key = hmac(&key, part);
        }
        format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope},SignedHeaders={names},Signature={}",
            self.access_key,
            hex::encode(hmac(&key, &text))
        )
    }
}

/// The path as AWS signs it: every byte percent-encoded except letters, digits and `-._~/`.
/// URLs leave more characters alone.
fn canonical_path(path: &str) -> String {
    let (mut out, mut bytes) = (String::new(), path.as_bytes());
    while let [first, rest @ ..] = bytes {
        let (byte, rest) = match (first, rest) {
            (b'%', [high, low, rest @ ..]) => {
                match (
                    char::from(*high).to_digit(16),
                    char::from(*low).to_digit(16),
                ) {
                    (Some(high), Some(low)) => ((high * 16 + low) as u8, rest),
                    _ => (b'%', &bytes[1..]),
                }
            }
            _ => (*first, rest),
        };
        if byte.is_ascii_alphanumeric() || b"-._~/".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
        bytes = rest;
    }
    out
}

/// Encode a query value the way AWS signs it.
pub(crate) fn encode(value: &str) -> String {
    value.bytes().fold(String::new(), |mut out, byte| {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
        out
    })
}

fn hmac(key: &[u8], text: &str) -> Vec<u8> {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("HMAC takes keys of any size");
    mac.update(text.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

/// `YYYYMMDDTHHMMSSZ`, with the date from days since 1970 by the usual era arithmetic.
pub(crate) fn timestamp(unix_secs: u64) -> String {
    let (days, secs) = (unix_secs / 86_400, unix_secs % 86_400);
    let shifted = days + 719_468;
    let (era, day_of_era) = (shifted / 146_097, shifted % 146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z",
        secs / 3_600,
        secs / 60 % 60,
        secs % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_match_known_dates() {
        for (secs, expected) in [
            (0, "19700101T000000Z"),
            (951_782_400, "20000229T000000Z"),
            (1_369_353_600, "20130524T000000Z"),
            (1_798_761_599, "20261231T235959Z"),
        ] {
            assert_eq!(timestamp(secs), expected);
        }
    }

    // "GET Object" from the AWS documentation on signing S3 requests in headers.
    #[test]
    fn signature_matches_the_published_example() {
        let credentials = Credentials {
            access_key: "AKIAIOSFODNN7EXAMPLE".into(),
            secret_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
            session_token: None,
            region: "us-east-1".into(),
        };
        let time = timestamp(1_369_353_600);
        let headers = [
            ("host", "examplebucket.s3.amazonaws.com".to_owned()),
            ("range", "bytes=0-9".to_owned()),
            (
                "x-amz-content-sha256",
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".to_owned(),
            ),
            ("x-amz-date", time.clone()),
        ];
        let authorization = credentials.authorization("GET\n/test.txt\n", &headers, &time);
        assert!(
            authorization.ends_with(
                "Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
            ),
            "{authorization}"
        );
    }

    // "GET Bucket (List Objects)" from the same page.
    #[test]
    fn queries_are_signed() -> Result<()> {
        let credentials = Credentials {
            access_key: "AKIAIOSFODNN7EXAMPLE".into(),
            secret_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
            session_token: None,
            region: "us-east-1".into(),
        };
        let url = Url::parse("https://examplebucket.s3.amazonaws.com/?max-keys=2&prefix=J")?;
        let signed = credentials.sign("GET", &url, b"", 1_369_353_600);
        assert!(signed.iter().any(|(_, value)| value.ends_with(
            "Signature=34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7"
        )));
        assert_eq!(encode("a/b+c=~"), "a%2Fb%2Bc%3D~");
        Ok(())
    }

    #[test]
    fn requests_are_signed_for_the_address_they_go_to() -> Result<()> {
        let mut credentials = Credentials {
            access_key: "id".into(),
            secret_key: "secret".into(),
            session_token: None,
            region: "auto".into(),
        };
        let now = 1_369_353_600;
        let sign = |credentials: &Credentials, url: &str| -> Result<Vec<(&str, String)>> {
            Ok(credentials.sign("GET", &Url::parse(url)?, b"", now))
        };
        let signed = sign(&credentials, "http://127.0.0.1:9000/b/date=2026/a%20b+c")?;
        let names: Vec<_> = signed.iter().map(|(name, _)| *name).collect();
        assert_eq!(
            names,
            ["x-amz-content-sha256", "x-amz-date", "authorization"]
        );
        let headers = [
            ("host", "127.0.0.1:9000".to_owned()),
            (names[0], signed[0].1.clone()),
            (names[1], signed[1].1.clone()),
        ];
        // AWS encodes characters that a URL may leave alone.
        let path = "/b/date%3D2026/a%20b%2Bc";
        let expected =
            credentials.authorization(&format!("GET\n{path}\n"), &headers, &timestamp(now));
        assert_eq!(signed[2].1, expected);
        assert!(expected.contains("SignedHeaders=host;x-amz-content-sha256;x-amz-date,"));
        assert!(expected.contains("Credential=id/20130524/auto/s3/aws4_request,"));
        assert!(!signed.iter().any(|(_, value)| value.contains("secret")));

        // Default ports are not part of the host, and a token is signed as well.
        credentials.session_token = Some("token".into());
        let signed = sign(&credentials, "https://account.example:443/b/x")?;
        assert_eq!(signed[2], ("x-amz-security-token", "token".to_owned()));
        assert!(signed[3].1.contains("x-amz-date;x-amz-security-token,"));
        Ok(())
    }

    #[test]
    fn object_addresses_stay_below_the_base() -> Result<()> {
        for base in ["https://host/bucket/chain", "https://host/bucket/chain/"] {
            let source = HttpSource::new(base)?;
            assert_eq!(
                source.url("index.json").as_str(),
                "https://host/bucket/chain/index.json"
            );
        }
        assert_eq!(
            HttpSource::new("https://host")?.url("a").as_str(),
            "https://host/a"
        );
        for bad in [
            "ftp://host/x",
            "https://user:pw@host/x",
            "https://host/x?y=1",
            "host/x",
        ] {
            assert!(HttpSource::new(bad).is_err(), "{bad}");
        }
        Ok(())
    }
}

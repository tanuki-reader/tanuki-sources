//! MangaFire's signed, encrypted API (`/api/v2`).
//!
//! Every call carries a `vrf` token, `<prefix>.<period>.<mac>`: `period` is the server's time in 10-minute
//! steps since the epoch, base 36, and `mac` the first 16 characters of the URL-safe base64 of
//! `HMAC-SHA256(key, "<period>\n<path>?<query>")` over the request target exactly as sent. A response
//! marked `x-enc: 1` is a 12-byte IV followed by AES-256-GCM over raw-deflated JSON.
//!
//! Both keys and the prefix live inside the site's obfuscated `polyfill-*.js` and change with its
//! (roughly daily) rebuild, so they're read the only way that keeps working: the app's browser imports
//! that script and runs its own signer once, while [`KEYS_PAGE`] records the keys it imports. A source keeps
//! nothing between calls, so each call reads the homepage again (a few KB) for the script's URL and the
//! server's clock; the host remembers the page's answer, so the browser only runs when the script changes.
//!
//! The server's clock, not the device's: the site refuses a token more than one period off its own time,
//! and a source has no clock anyway. Every response's `Date` header moves it on.

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hmac::{Hmac, Mac};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use sha2::Sha256;
use tanuki_source_api::*;

use crate::{BASE, REFERER};

/// One signing period: tokens name the 10-minute window they were made in.
const PERIOD_MS: i64 = 10 * 60 * 1000;
/// Tries per request: enough to recover from one stale clock, one key rotation and one captcha.
const MAX_ATTEMPTS: usize = 4;
/// AES-GCM's IV, which leads an encrypted body.
const IV_SIZE: usize = 12;
/// What a decrypted body may inflate to. The largest real one (a 200-chapter page) is ~40 KB.
const MAX_JSON_BYTES: usize = 16 * 1024 * 1024;
/// The cookie MangaFire's captcha sets once passed.
const CHECK_COOKIE: &str = "waf_pass";

/// The page the host's browser runs to read the keys: imports the site's script (`{SCRIPT}`) as the site
/// does, has it sign one URL, and reports the prefix from that token with the raw keys it handed to
/// `crypto.subtle.importKey` (HMAC for signing, AES-GCM for responses). Never fetches anything itself.
const KEYS_PAGE: &str = r#"<!doctype html>
<script type="module">
const keys = {};
const importKey = SubtleCrypto.prototype.importKey;
SubtleCrypto.prototype.importKey = function (format, key, algorithm) {
  const name = typeof algorithm === 'string' ? algorithm : algorithm && algorithm.name;
  if (format === 'raw' && name && !(name in keys)) {
    keys[name] = Array.from(new Uint8Array(key), (b) => b.toString(16).padStart(2, '0')).join('');
  }
  return importKey.apply(this, arguments);
};
try {
  const site = await import('{SCRIPT}');
  const sign = Object.values(site).find((value) => typeof value === 'function' && value.length === 2);
  if (!sign) throw new Error('the site script has no request signer');
  const signed = await sign({ url: location.origin + '/api/v2/me' }, (config) => config.url);
  const vrf = new URL(signed.url).searchParams.get('vrf') || '';
  tanuki.resolve(JSON.stringify({ prefix: vrf.split('.')[0], sign: keys['HMAC'] || '', data: keys['AES-GCM'] || '' }));
} catch (error) {
  tanuki.reject(String((error && error.message) || error));
}
</script>"#;

/// What signs and decrypts: the token prefix and the two keys.
#[derive(Debug, PartialEq)]
pub(crate) struct Keys {
    prefix: String,
    sign: Vec<u8>,
    data: Vec<u8>,
}

/// One export call's connection to the API: the keys, the site script they came from, and the last time
/// the server reported.
pub(crate) struct Api {
    keys: Keys,
    script: String,
    server_ms: i64,
}

impl Api {
    /// Reads the homepage for the site script and the server's time, then the keys.
    pub(crate) fn open() -> Result<Self, AbiError> {
        let home = fetch(&HttpRequest::get(format!("{BASE}/")).header("Referer", REFERER))?;
        if !(200..300).contains(&home.status) {
            return Err(http_error(home.status, None));
        }
        let script = script_url(&home.text())
            .ok_or_else(|| AbiError::with_code("MangaFire's page has no signing script.", "parse"))?;
        let server_ms = server_time(&home)
            .ok_or_else(|| AbiError::with_code("MangaFire sent no server time.", "parse"))?;
        let keys = read_keys(&script, false)?;
        Ok(Self { keys, script, server_ms })
    }

    /// GETs `path` with `params` (key, decoded value), signed, and decodes its JSON, recovering from a
    /// stale clock, a key rotation and a captcha along the way.
    pub(crate) fn get<T: DeserializeOwned>(&mut self, path: &str, params: &[(&str, String)]) -> Result<T, AbiError> {
        let target = request_target(path, params);
        let mut last_error = None;
        for _ in 0..MAX_ATTEMPTS {
            let url = format!("{BASE}{target}{}vrf={}", if params.is_empty() { '?' } else { '&' }, self.token(&target));
            let response = fetch(
                &HttpRequest::get(url).header("Accept", "application/json").header("Referer", REFERER),
            )?;
            if let Some(now) = server_time(&response) {
                self.server_ms = now;
            }
            if (200..300).contains(&response.status) {
                let json = if header(&response, "x-enc") == Some("1") {
                    decrypt(&self.keys.data, response.body())?
                } else {
                    response.body().to_vec()
                };
                return serde_json::from_slice(&json)
                    .map_err(|e| AbiError::with_code(format!("Could not parse MangaFire response: {e}"), "parse"));
            }

            let code = error_code(response.body());
            match (response.status, code.as_deref()) {
                // The clock moved on with this response's Date: sign again.
                (403, Some("token_expired")) => {}
                // The site was rebuilt with new keys. Read them past the host's memory of the old page.
                (403, Some("key_retired" | "invalid_token")) => self.keys = read_keys(&self.script, true)?,
                (403, Some("captcha_required")) => pass_check()?,
                _ => return Err(http_error(response.status, code.as_deref())),
            }
            last_error = Some(http_error(response.status, code.as_deref()));
        }
        Err(last_error.unwrap_or_else(|| http_error(403, None)))
    }

    fn token(&self, target: &str) -> String {
        sign(&self.keys, self.server_ms, target)
    }
}

/// `path?query` as it goes on the wire, which is also what the token signs: keys and values
/// percent-encoded, in the order given.
pub(crate) fn request_target(path: &str, params: &[(&str, String)]) -> String {
    if params.is_empty() {
        return path.to_string();
    }
    let query: Vec<String> =
        params.iter().map(|(key, value)| format!("{}={}", percent_encode(key), percent_encode(value))).collect();
    format!("{path}?{}", query.join("&"))
}

/// The `vrf` token for `target` at the server time `now_ms`.
pub(crate) fn sign(keys: &Keys, now_ms: i64, target: &str) -> String {
    let period = base36(now_ms.div_euclid(PERIOD_MS));
    // An HMAC takes a key of any length, so this never fails; if it did, the empty token is refused.
    let Ok(mut mac) = <Hmac<Sha256> as Mac>::new_from_slice(&keys.sign) else {
        return String::new();
    };
    mac.update(format!("{period}\n{target}").as_bytes());
    let digest = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
    format!("{}.{period}.{}", keys.prefix, &digest[..16])
}

/// Decrypts an `x-enc: 1` body: IV, then AES-256-GCM over raw-deflated JSON.
pub(crate) fn decrypt(key: &[u8], body: &[u8]) -> Result<Vec<u8>, AbiError> {
    let failed = || AbiError::with_code("Could not decrypt MangaFire's response.", "parse");
    if body.len() < IV_SIZE {
        return Err(failed());
    }
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| failed())?;
    let deflated = cipher.decrypt(Nonce::from_slice(&body[..IV_SIZE]), &body[IV_SIZE..]).map_err(|_| failed())?;
    miniz_oxide::inflate::decompress_to_vec_with_limit(&deflated, MAX_JSON_BYTES).map_err(|_| failed())
}

/// The site script's absolute URL, out of the homepage's `<script>`/`<link>` tags.
pub(crate) fn script_url(html: &str) -> Option<String> {
    let at = html.find("/polyfill-")?;
    let start = html[..at].rfind('"')? + 1;
    let end = at + html[at..].find('"')?;
    let url = &html[start..end];
    (url.starts_with("https://") && url.ends_with(".js")).then(|| url.to_string())
}

/// Runs [`KEYS_PAGE`] over `script`. `fresh` adds a query string to the script's URL, which makes the page
/// one the host hasn't answered before, so it runs again instead of repeating keys the site retired.
fn read_keys(script: &str, fresh: bool) -> Result<Keys, AbiError> {
    let script = if fresh { format!("{script}?fresh=1") } else { script.to_string() };
    let html = KEYS_PAGE.replace("{SCRIPT}", &script);
    let reply = browser(&BrowserRequest { url: format!("{BASE}/"), html: Some(html), cookie: None })?;
    parse_keys(&reply).ok_or_else(|| AbiError::with_code("Could not read MangaFire's signing keys.", "parse"))
}

pub(crate) fn parse_keys(reply: &str) -> Option<Keys> {
    #[derive(Deserialize)]
    struct Reply {
        prefix: String,
        sign: String,
        data: String,
    }
    let reply: Reply = serde_json::from_str(reply).ok()?;
    let keys = Keys { prefix: reply.prefix, sign: hex(&reply.sign)?, data: hex(&reply.data)? };
    (!keys.prefix.is_empty() && !keys.sign.is_empty() && keys.data.len() == 32).then_some(keys)
}

/// Puts MangaFire's captcha in front of the user and waits for it to be passed. The host keeps the cookie
/// it sets for the requests that follow.
fn pass_check() -> Result<(), AbiError> {
    let check = BrowserRequest {
        url: format!("{BASE}/@waf/challenge?return=/"),
        html: None,
        cookie: Some(CHECK_COOKIE.to_string()),
    };
    browser(&check).map(|_| ()).map_err(|error| {
        AbiError::with_code(
            format!("MangaFire wants a captcha solved first ({})", error.code.as_deref().unwrap_or("failed")),
            "captcha",
        )
    })
}

/// The `code` (or `error`) MangaFire puts in an error body.
fn error_code(body: &[u8]) -> Option<String> {
    #[derive(Deserialize)]
    struct ErrorBody {
        code: Option<String>,
        error: Option<String>,
    }
    let body: ErrorBody = serde_json::from_slice(body).ok()?;
    body.code.or(body.error)
}

fn http_error(status: i32, code: Option<&str>) -> AbiError {
    let message = match code {
        Some(code) => format!("MangaFire returned HTTP {status} ({code})"),
        None => format!("MangaFire returned HTTP {status}"),
    };
    AbiError::with_code(message, "http")
}

fn header<'a>(response: &'a HttpResponse, name: &str) -> Option<&'a str> {
    response.headers.iter().find(|(key, _)| key.eq_ignore_ascii_case(name)).map(|(_, value)| value.as_str())
}

fn server_time(response: &HttpResponse) -> Option<i64> {
    parse_http_date(header(response, "date")?)
}

/// An HTTP `Date` (`Sun, 27 Dec 2026 20:50:25 GMT`) as epoch milliseconds.
pub(crate) fn parse_http_date(value: &str) -> Option<i64> {
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let mut parts = value.split_whitespace().skip(1);
    let day: i64 = parts.next()?.parse().ok()?;
    let month_name = parts.next()?;
    let month = MONTHS.iter().position(|m| *m == month_name)? as i64 + 1;
    let year: i64 = parts.next()?.parse().ok()?;
    let mut clock = parts.next()?.split(':').map(|n| n.parse::<i64>().ok());
    let (hour, minute, second) = (clock.next()??, clock.next()??, clock.next()??);
    let seconds = days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second;
    Some(seconds * 1000)
}

fn base36(mut n: i64) -> String {
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut out = Vec::new();
    loop {
        out.push(DIGITS[(n % 36) as usize]);
        n /= 36;
        if n == 0 {
            break;
        }
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
}

fn hex(text: &str) -> Option<Vec<u8>> {
    if text.len() % 2 != 0 {
        return None;
    }
    (0..text.len()).step_by(2).map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Captured from mangafire.to on 2026-12-27: the keys its script imported, and a token it made with them.
    const PREFIX: &str = "je9";
    const SIGN_KEY: &str = "11212a696c71ddca7f42d67482976d37bcbfbb5179bbf1df0a15df4f71d1b33a";
    const DATA_KEY: &str = "8079d222dce5a747cd023c14663da27ef226bc8647390521f4c7cf730b7782f5";

    fn keys() -> Keys {
        Keys { prefix: PREFIX.into(), sign: hex(SIGN_KEY).unwrap(), data: hex(DATA_KEY).unwrap() }
    }

    #[test]
    fn signs_like_the_site() {
        // The site's own token for /api/v2/me, made at 1798404530652 ms (period "1s8rg").
        assert_eq!(sign(&keys(), 1_798_404_530_652, "/api/v2/me"), "je9.1s8rg.17KiQv515AueEb7i");
        // Any time inside the same 10-minute window gives the same token.
        assert_eq!(sign(&keys(), 1_798_404_000_000, "/api/v2/me"), "je9.1s8rg.17KiQv515AueEb7i");
    }

    #[test]
    fn decrypts_a_captured_response() {
        let body = include_bytes!("../fixtures/titles.enc");
        let json = String::from_utf8(decrypt(&keys().data, body).unwrap()).unwrap();
        assert!(json.starts_with(r#"{"data":[{"id":"yqwpx","slug":"overgeared""#), "{json}");
        assert!(decrypt(&hex(SIGN_KEY).unwrap(), body).is_err(), "the wrong key must fail, not garble");
    }

    #[test]
    fn targets_are_encoded_as_sent() {
        let params = [("languages[]", "en".to_string()), ("keyword", "one piece".to_string())];
        assert_eq!(request_target("/api/v2/titles", &params), "/api/v2/titles?languages%5B%5D=en&keyword=one%20piece");
        assert_eq!(request_target("/api/v2/titles/dkw", &[]), "/api/v2/titles/dkw");
    }

    #[test]
    fn reads_the_script_url_and_the_server_time() {
        let html = r#"<link rel="modulepreload" href="https://s.mfcdn.nl/build/mf24/assets/polyfill-my57isbdD9ymL-WQ.js">"#;
        assert_eq!(script_url(html).as_deref(), Some("https://s.mfcdn.nl/build/mf24/assets/polyfill-my57isbdD9ymL-WQ.js"));
        assert_eq!(script_url("<html></html>"), None);
        assert_eq!(parse_http_date("Sun, 27 Dec 2026 20:50:25 GMT"), Some(1_798_404_625_000));
        assert_eq!(parse_http_date("garbage"), None);
    }

    #[test]
    fn parses_the_key_page_reply() {
        let reply = format!(r#"{{"prefix":"{PREFIX}","sign":"{SIGN_KEY}","data":"{DATA_KEY}"}}"#);
        assert_eq!(parse_keys(&reply), Some(keys()));
        assert_eq!(parse_keys(r#"{"prefix":"","sign":"00","data":"00"}"#), None);
    }

    #[test]
    fn reads_error_codes() {
        assert_eq!(error_code(br#"{"message":"Token expired.","code":"token_expired"}"#).as_deref(), Some("token_expired"));
        assert_eq!(error_code(br#"{"error":"captcha_required"}"#).as_deref(), Some("captcha_required"));
        assert_eq!(error_code(b"<html>"), None);
    }
}

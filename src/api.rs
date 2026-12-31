//! Discovery of fast.com test servers.
//!
//! fast.com embeds an API token in its JavaScript bundle. That token is
//! exchanged with `api.fast.com` for a short-lived list of Netflix Open
//! Connect servers close to the caller.

use anyhow::{Context, Result, bail};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};

const SITE: &str = "https://fast.com";
const API: &str = "https://api.fast.com/netflix/speedtest/v2";
/// Token fast.com has shipped for years; used if scraping the site fails.
const FALLBACK_TOKEN: &str = "YXNkZmFzZGxmbnNkYWZoYXNkZmhrYWxm";

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Location {
    #[serde(default)]
    pub city: String,
    #[serde(default)]
    pub country: String,
}

impl std::fmt::Display for Location {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (self.city.is_empty(), self.country.is_empty()) {
            (false, false) => write!(f, "{}, {}", self.city, self.country),
            (false, true) => write!(f, "{}", self.city),
            (true, false) => write!(f, "{}", self.country),
            (true, true) => write!(f, "unknown"),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ClientInfo {
    #[serde(default)]
    pub ip: String,
    #[serde(default)]
    pub asn: String,
    #[serde(default)]
    pub location: Location,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Target {
    pub url: String,
    #[serde(default)]
    pub location: Location,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Discovery {
    #[serde(default)]
    pub client: ClientInfo,
    pub targets: Vec<Target>,
}

/// Path of the application bundle referenced by the fast.com landing page.
fn find_script(html: &str) -> Option<&str> {
    let start = html.find("/app-")?;
    let len = html[start..].find(".js")? + ".js".len();
    let path = &html[start..start + len];
    (!path.contains(['"', '\'', ' ', '<', '>'])).then_some(path)
}

/// API token embedded in the application bundle.
fn find_token(js: &str) -> Option<&str> {
    const KEY: &str = "token:\"";
    let start = js.find(KEY)? + KEY.len();
    let len = js[start..].find('"')?;
    let token = &js[start..start + len];
    (!token.is_empty() && token.chars().all(|c| c.is_ascii_alphanumeric())).then_some(token)
}

async fn scrape_token(client: &Client) -> Result<String> {
    let get = |url: String| async move {
        client
            .get(url)
            .send()
            .await?
            .error_for_status()?
            .text()
            .await
    };
    let html = get(SITE.to_string()).await?;
    let script = find_script(&html).context("no app script on fast.com")?;
    let js = get(format!("{SITE}{script}")).await?;
    Ok(find_token(&js)
        .context("no token in fast.com script")?
        .to_string())
}

/// Ask fast.com for up to `count` nearby test servers.
pub async fn discover(client: &Client, count: usize) -> Result<Discovery> {
    let token = scrape_token(client)
        .await
        .unwrap_or_else(|_| FALLBACK_TOKEN.to_string());
    let url = format!("{API}?https=true&token={token}&urlCount={count}");
    let discovery: Discovery = client
        .get(url)
        .send()
        .await
        .context("could not reach api.fast.com")?
        .error_for_status()
        .context("api.fast.com rejected the request")?
        .json()
        .await
        .context("unexpected response from api.fast.com")?;
    if discovery.targets.is_empty() {
        bail!("fast.com returned no test servers");
    }
    Ok(discovery)
}

/// Turn a target URL into one addressing the byte range `0..=last`.
///
/// A download of this URL yields `last + 1` bytes (the server treats `0-0`
/// as an empty payload, which makes it useful as a ping).
pub fn range_url(target: &str, last: u64) -> Result<Url> {
    let mut url = Url::parse(target).with_context(|| format!("bad server URL {target}"))?;
    let path = format!("{}/range/0-{last}", url.path().trim_end_matches('/'));
    url.set_path(&path);
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_script_and_token() {
        let html = r#"<body><script src="/app-0bffe1.js"></script></body>"#;
        assert_eq!(find_script(html), Some("/app-0bffe1.js"));
        assert_eq!(find_script("<html></html>"), None);

        let js = r#"x={endpoint:"api.fast.com/netflix/speedtest/v2",token:"YXNkZm",urlCount:5}"#;
        assert_eq!(find_token(js), Some("YXNkZm"));
        assert_eq!(find_token("token:\"\""), None);
        assert_eq!(find_token("nothing here"), None);
    }

    #[test]
    fn builds_range_urls() {
        let url = range_url("https://x.oca.nflxvideo.net/speedtest?c=us&t=abc", 2047).unwrap();
        assert_eq!(
            url.as_str(),
            "https://x.oca.nflxvideo.net/speedtest/range/0-2047?c=us&t=abc"
        );
    }

    #[test]
    fn parses_discovery() {
        let body = r#"{"client":{"ip":"192.0.2.1","asn":"64500","location":{"city":"A","country":"B"}},
            "targets":[{"name":"n","url":"https://h/speedtest?t=1","location":{"city":"C","country":"D"}}]}"#;
        let d: Discovery = serde_json::from_str(body).unwrap();
        assert_eq!(d.client.location.to_string(), "A, B");
        assert_eq!(d.targets[0].location.to_string(), "C, D");
    }
}

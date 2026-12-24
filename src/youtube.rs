//! YouTube Data API v3: OAuth (loopback + PKCE), token storage in a
//! user-only file, listing the channel's uploads and updating title/description/thumbnail.
//!
//! Videos are uploaded manually in YouTube Studio (API uploads from an unaudited
//! project are locked private), then matched to local recordings by the original
//! upload file name, which the API exposes to the channel owner.

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const SCOPE: &str = "https://www.googleapis.com/auth/youtube";
const API: &str = "https://www.googleapis.com/youtube/v3";

pub fn app_support_dir() -> PathBuf {
    dirs::data_dir().unwrap_or_default().join("episode-studio")
}

pub fn client_secret_path() -> PathBuf {
    app_support_dir().join("client_secret.json")
}

/// OAuth tokens live in a 0600 file (like gh and gcloud do). The Keychain was
/// tried first, but macOS keeps re-prompting for ad-hoc signed builds because
/// "Always Allow" cannot stick without a stable signing identity.
fn token_path() -> PathBuf {
    app_support_dir().join("youtube_token.json")
}

#[derive(Clone, Debug, Deserialize)]
struct ClientSecret {
    client_id: String,
    client_secret: String,
    auth_uri: String,
    token_uri: String,
}

fn load_client() -> Result<ClientSecret> {
    let path = client_secret_path();
    let raw: Value = serde_json::from_slice(
        &std::fs::read(&path).with_context(|| format!("missing OAuth client file at {}", path.display()))?,
    )?;
    let inner = raw.get("installed").or_else(|| raw.get("web")).context("unexpected client_secret.json format")?;
    Ok(serde_json::from_value(inner.clone())?)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Tokens {
    refresh_token: String,
    access_token: String,
    /// Unix seconds
    expires_at: u64,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

fn load_tokens() -> Option<Tokens> {
    serde_json::from_slice(&std::fs::read(token_path()).ok()?).ok()
}

fn store_tokens(t: &Tokens) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::create_dir_all(app_support_dir())?;
    let tmp = token_path().with_extension("json.tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
    f.write_all(&serde_json::to_vec(t)?)?;
    f.sync_all()?;
    std::fs::rename(&tmp, token_path())?;
    Ok(())
}

pub fn disconnect() {
    let _ = std::fs::remove_file(token_path());
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(60)))
        .build()
        .new_agent()
}

fn random_b64(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).expect("system RNG unavailable");
    URL_SAFE_NO_PAD.encode(buf)
}

/// Runs the OAuth consent flow in the default browser and stores the tokens.
/// Blocks until the browser redirects back (or 5 minutes pass).
pub fn connect() -> Result<()> {
    let client = load_client()?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    let redirect = format!("http://127.0.0.1:{port}");
    let verifier = random_b64(64);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let state = random_b64(16);

    let query: String = form_urlencoded::Serializer::new(String::new())
        .append_pair("client_id", &client.client_id)
        .append_pair("redirect_uri", &redirect)
        .append_pair("response_type", "code")
        .append_pair("scope", SCOPE)
        .append_pair("access_type", "offline")
        // Always ask, so Google returns a refresh token even on re-connects
        .append_pair("prompt", "consent select_account")
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", &state)
        .finish();
    std::process::Command::new("open").arg(format!("{}?{query}", client.auth_uri)).status()?;

    let code = wait_for_code(&listener, &state)?;

    let mut resp = agent().post(&client.token_uri).send_form([
        ("code", code.as_str()),
        ("client_id", client.client_id.as_str()),
        ("client_secret", client.client_secret.as_str()),
        ("redirect_uri", redirect.as_str()),
        ("grant_type", "authorization_code"),
        ("code_verifier", verifier.as_str()),
    ])?;
    let status = resp.status().as_u16();
    let body: Value = resp.body_mut().read_json()?;
    if status != 200 {
        bail!("token exchange failed: {body}");
    }
    let refresh = body["refresh_token"].as_str().context("Google returned no refresh token")?;
    store_tokens(&Tokens {
        refresh_token: refresh.to_string(),
        access_token: body["access_token"].as_str().unwrap_or_default().to_string(),
        expires_at: now() + body["expires_in"].as_u64().unwrap_or(0),
    })
}

fn wait_for_code(listener: &TcpListener, state: &str) -> Result<String> {
    listener.set_nonblocking(true)?;
    let deadline = Instant::now() + Duration::from_secs(300);
    loop {
        if Instant::now() > deadline {
            bail!("timed out waiting for the browser sign-in");
        }
        let (mut stream, _) = match listener.accept() {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        stream.set_nonblocking(false)?;
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line)?;
        let target = line.split_whitespace().nth(1).unwrap_or("/");
        let query = target.split_once('?').map(|(_, q)| q).unwrap_or("");
        let params: BTreeMap<String, String> = form_urlencoded::parse(query.as_bytes()).into_owned().collect();

        let (ok, msg) = if let Some(err) = params.get("error") {
            (false, format!("Sign-in failed: {err}"))
        } else if params.get("state").map(String::as_str) != Some(state) {
            (false, "Ignored request with a wrong state".to_string())
        } else if params.contains_key("code") {
            (true, "Episode Studio is connected to YouTube. You can close this tab.".to_string())
        } else {
            // Favicon or other stray request: answer and keep waiting
            let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
            continue;
        };
        let html = format!("<html><body style=\"font-family:sans-serif;padding:3em\"><h2>{msg}</h2></body></html>");
        let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\r\n{html}", html.len());
        if ok {
            return Ok(params["code"].clone());
        }
        if params.contains_key("error") {
            bail!("{msg}");
        }
    }
}

/// Returns a valid access token, refreshing it when needed. A revoked or
/// expired refresh token (7 days while the OAuth app is in "Testing") clears
/// the stored tokens so the UI asks to reconnect.
fn access_token() -> Result<String> {
    let mut t = load_tokens().ok_or_else(|| anyhow!(NotConnected))?;
    if t.expires_at > now() + 60 {
        return Ok(t.access_token);
    }
    let client = load_client()?;
    let mut resp = agent().post(&client.token_uri).send_form([
        ("client_id", client.client_id.as_str()),
        ("client_secret", client.client_secret.as_str()),
        ("refresh_token", t.refresh_token.as_str()),
        ("grant_type", "refresh_token"),
    ])?;
    let status = resp.status().as_u16();
    let body: Value = resp.body_mut().read_json()?;
    if status != 200 {
        if body["error"] == "invalid_grant" {
            disconnect();
            return Err(anyhow!(NotConnected));
        }
        bail!("token refresh failed: {body}");
    }
    t.access_token = body["access_token"].as_str().unwrap_or_default().to_string();
    t.expires_at = now() + body["expires_in"].as_u64().unwrap_or(0);
    store_tokens(&t)?;
    Ok(t.access_token)
}

/// Marker error: the user must (re)connect.
#[derive(Debug)]
pub struct NotConnected;

impl std::fmt::Display for NotConnected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "YouTube is not connected (or the sign-in expired); connect again")
    }
}

impl std::error::Error for NotConnected {}

pub fn is_not_connected(e: &anyhow::Error) -> bool {
    e.downcast_ref::<NotConnected>().is_some()
}

fn api_get(path: &str, params: &[(&str, &str)]) -> Result<Value> {
    let token = access_token()?;
    let mut req = agent().get(format!("{API}/{path}")).header("Authorization", format!("Bearer {token}"));
    for (k, v) in params {
        req = req.query(*k, *v);
    }
    let mut resp = req.call()?;
    let status = resp.status().as_u16();
    let body: Value = resp.body_mut().read_json()?;
    if status != 200 {
        bail!("YouTube API {path}: {}", api_error(&body));
    }
    Ok(body)
}

fn api_error(body: &Value) -> String {
    body["error"]["message"].as_str().map(String::from).unwrap_or_else(|| body.to_string())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Channel {
    pub id: String,
    pub title: String,
    pub uploads_playlist: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Upload {
    pub id: String,
    pub title: String,
    pub description: String,
    pub privacy: String,
    pub file_name: Option<String>,
    pub published_at: String,
    pub thumbnail_url: Option<String>,
}

pub fn channel() -> Result<Channel> {
    let body = api_get("channels", &[("part", "snippet,contentDetails"), ("mine", "true")])?;
    let item = body["items"].get(0).context("this Google account has no YouTube channel")?;
    Ok(Channel {
        id: item["id"].as_str().unwrap_or_default().into(),
        title: item["snippet"]["title"].as_str().unwrap_or_default().into(),
        uploads_playlist: item["contentDetails"]["relatedPlaylists"]["uploads"]
            .as_str()
            .context("channel has no uploads playlist")?
            .into(),
    })
}

/// Most recent uploads (private, unlisted and scheduled included), newest first.
pub fn recent_uploads(ch: &Channel, max: usize) -> Result<Vec<Upload>> {
    let mut ids: Vec<String> = Vec::new();
    let mut page: Option<String> = None;
    while ids.len() < max {
        let mut params = vec![("part", "contentDetails"), ("playlistId", ch.uploads_playlist.as_str()), ("maxResults", "50")];
        if let Some(p) = &page {
            params.push(("pageToken", p.as_str()));
        }
        let body = api_get("playlistItems", &params)?;
        for it in body["items"].as_array().into_iter().flatten() {
            if let Some(id) = it["contentDetails"]["videoId"].as_str() {
                ids.push(id.to_string());
            }
        }
        page = body["nextPageToken"].as_str().map(String::from);
        if page.is_none() {
            break;
        }
    }
    ids.truncate(max);

    let mut out = Vec::new();
    for chunk in ids.chunks(50) {
        let joined = chunk.join(",");
        let body = api_get("videos", &[("part", "snippet,status,fileDetails"), ("id", &joined), ("maxResults", "50")])?;
        for v in body["items"].as_array().into_iter().flatten() {
            let sn = &v["snippet"];
            out.push(Upload {
                id: v["id"].as_str().unwrap_or_default().into(),
                title: sn["title"].as_str().unwrap_or_default().into(),
                description: sn["description"].as_str().unwrap_or_default().into(),
                privacy: v["status"]["privacyStatus"].as_str().unwrap_or_default().into(),
                file_name: v["fileDetails"]["fileName"].as_str().map(String::from),
                published_at: sn["publishedAt"].as_str().unwrap_or_default().into(),
                thumbnail_url: sn["thumbnails"]["medium"]["url"].as_str().map(String::from),
            });
        }
    }
    out.sort_by(|a, b| b.published_at.cmp(&a.published_at));
    Ok(out)
}

/// Finds the upload whose original file name matches the recording's.
pub fn match_upload<'a>(uploads: &'a [Upload], recording_name: &str) -> Option<&'a Upload> {
    let stem = |s: &str| Path::new(s).file_stem().map(|x| x.to_string_lossy().to_lowercase()).unwrap_or_default();
    let target = stem(recording_name);
    uploads.iter().find(|u| u.file_name.as_deref().is_some_and(|f| stem(f) == target))
}

/// Sets title and description, keeping every other snippet field (category,
/// tags, language) as it is: videos.update replaces the whole snippet.
pub fn update_metadata(video_id: &str, title: &str, description: &str) -> Result<()> {
    let body = api_get("videos", &[("part", "snippet"), ("id", video_id)])?;
    let mut snippet = body["items"].get(0).context("video not found")?["snippet"].clone();
    snippet["title"] = json!(title);
    snippet["description"] = json!(description);
    // Read-only fields the API rejects on update
    if let Some(obj) = snippet.as_object_mut() {
        for k in ["publishedAt", "channelId", "channelTitle", "thumbnails", "localized", "liveBroadcastContent"] {
            obj.remove(k);
        }
    }
    let token = access_token()?;
    let mut resp = agent()
        .put(format!("{API}/videos"))
        .query("part", "snippet")
        .header("Authorization", format!("Bearer {token}"))
        .send_json(json!({ "id": video_id, "snippet": snippet }))?;
    if resp.status().as_u16() != 200 {
        let body: Value = resp.body_mut().read_json().unwrap_or_default();
        bail!("could not update video: {}", api_error(&body));
    }
    Ok(())
}

/// Uploads a custom thumbnail (JPEG, max 2 MB). Requires a phone-verified channel.
pub fn set_thumbnail(video_id: &str, jpeg: &Path) -> Result<()> {
    let bytes = std::fs::read(jpeg)?;
    if bytes.len() > 2 * 1024 * 1024 {
        bail!("thumbnail is larger than 2 MB");
    }
    let token = access_token()?;
    let mut resp = agent()
        .post("https://www.googleapis.com/upload/youtube/v3/thumbnails/set")
        .query("videoId", video_id)
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", "image/jpeg")
        .send(&bytes[..])?;
    if resp.status().as_u16() != 200 {
        let body: Value = resp.body_mut().read_json().unwrap_or_default();
        bail!("could not set thumbnail: {}", api_error(&body));
    }
    Ok(())
}

/// Manual links (recording file name -> video id) for uploads that could not be
/// matched by file name, stored next to series.json.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Links {
    pub by_file: BTreeMap<String, String>,
}

const LINKS_FILE: &str = "youtube_links.json";

impl Links {
    pub fn load(output_dir: &Path) -> Self {
        std::fs::read(output_dir.join(LINKS_FILE))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, output_dir: &Path) -> Result<()> {
        std::fs::create_dir_all(output_dir)?;
        std::fs::write(output_dir.join(LINKS_FILE), serde_json::to_vec_pretty(self)?)?;
        Ok(())
    }
}

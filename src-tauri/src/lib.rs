use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Timelike, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Emitter, Manager, State};

// ---- Serde types ----

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LimitInfo {
    pub pct: Option<i32>,
    pub reset_at: Option<String>,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FallbackInfo {
    pub available: bool,
    pub pct: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageData {
    pub session: LimitInfo,
    pub weekly: LimitInfo,
    pub overage: LimitInfo,
    pub fallback: FallbackInfo,
    pub updated_at: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct TokenStats {
    pub input: i64,
    pub output: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnalyticsData {
    pub by_project: HashMap<String, TokenStats>,
    pub by_branch: HashMap<String, TokenStats>,
    pub by_hour: Vec<i64>,
    pub by_day: HashMap<String, i64>,
    pub by_tool: HashMap<String, i64>,
    pub by_skill: HashMap<String, i64>,
    pub days: i32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    pub id: String,
    pub email: Option<String>,
    pub short: String,
    #[serde(skip)]
    pub config_dir: PathBuf,
    #[serde(skip)]
    pub keychain_service: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountUsage {
    pub account: Account,
    pub usage: UsageData,
}

// ---- App State ----

pub struct AppState {
    pub cached_data: Mutex<Option<Vec<AccountUsage>>>,
    pub analytics_cache: Mutex<HashMap<(String, i32), (AnalyticsData, u64)>>,
    pub client: reqwest::Client,
}

// ---- Tray icon ----

fn create_tray_icon() -> tauri::image::Image<'static> {
    let w = 36u32;
    let h = 36u32;
    let mut rgba = vec![0u8; (w * h * 4) as usize];

    let fill = |rgba: &mut Vec<u8>, x: u32, y: u32, fw: u32, fh: u32| {
        for dy in 0..fh {
            for dx in 0..fw {
                let px = x + dx;
                let py = y + dy;
                if px < w && py < h {
                    let i = ((py * w + px) * 4) as usize;
                    rgba[i] = 0;
                    rgba[i + 1] = 0;
                    rgba[i + 2] = 0;
                    rgba[i + 3] = 255;
                }
            }
        }
    };

    fill(&mut rgba, 0, 0, 4, 36);   // spine
    fill(&mut rgba, 4, 6, 24, 10);  // top bar
    fill(&mut rgba, 4, 20, 14, 10); // bottom bar

    tauri::image::Image::new_owned(rgba, w, h)
}

// ---- Token reading ----

fn extract_access_token(blob: &str) -> Option<String> {
    let blob = blob.trim();
    if blob.is_empty() {
        return None;
    }
    if let Ok(data) = serde_json::from_str::<serde_json::Value>(blob) {
        if let Some(token) = data.get("accessToken").and_then(|v| v.as_str()) {
            return Some(token.to_string());
        }
        if let Some(obj) = data.as_object() {
            for val in obj.values() {
                if let Some(token) = val.get("accessToken").and_then(|v| v.as_str()) {
                    return Some(token.to_string());
                }
            }
        }
    }
    // Regex fallback
    if let Some(start) = blob.find("\"accessToken\"") {
        let rest = &blob[start + 13..];
        if let Some(colon) = rest.find(':') {
            let after = rest[colon + 1..].trim();
            if after.starts_with('"') {
                let inner = &after[1..];
                if let Some(end) = inner.find('"') {
                    return Some(inner[..end].to_string());
                }
            }
        }
    }
    None
}

fn read_token(account: &Account) -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let username = std::env::var("USER").unwrap_or_default();
        if !username.is_empty() {
            if let Ok(output) = std::process::Command::new("security")
                .args([
                    "find-generic-password",
                    "-s",
                    &account.keychain_service,
                    "-a",
                    &username,
                    "-w",
                ])
                .output()
            {
                if output.status.success() {
                    let blob = String::from_utf8_lossy(&output.stdout);
                    if let Some(token) = extract_access_token(&blob) {
                        return Some(token);
                    }
                }
            }
        }
    }

    let contents = std::fs::read_to_string(account.config_dir.join(".credentials.json")).ok()?;
    extract_access_token(&contents)
}

// ---- Account discovery ----

// Claude Code suffixes the keychain service with the first 8 hex chars of
// sha256(CLAUDE_CONFIG_DIR) for any config dir other than the default.
fn keychain_service_for(config_dir: &Path, is_default: bool) -> String {
    if is_default {
        return "Claude Code-credentials".to_string();
    }
    let digest = Sha256::digest(config_dir.to_string_lossy().as_bytes());
    let hex: String = digest.iter().map(|b| format!("{:02x}", b)).collect();
    format!("Claude Code-credentials-{}", &hex[..8])
}

fn read_email(home: &Path, config_dir: &Path, is_default: bool) -> Option<String> {
    let path = if is_default {
        home.join(".claude.json")
    } else {
        config_dir.join(".claude.json")
    };
    let contents = std::fs::read_to_string(path).ok()?;
    let data: serde_json::Value = serde_json::from_str(&contents).ok()?;
    data.get("oauthAccount")?
        .get("emailAddress")?
        .as_str()
        .map(|s| s.to_string())
}

fn candidate_config_dirs(home: &Path) -> Vec<PathBuf> {
    let default_dir = home.join(".claude");
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(home)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.is_dir()
                        && *p != default_dir
                        && p.file_name()
                            .and_then(|n| n.to_str())
                            .map(|n| n.starts_with(".claude"))
                            .unwrap_or(false)
                })
                .collect()
        })
        .unwrap_or_default();
    if let Ok(env_dir) = std::env::var("CLAUDE_CONFIG_DIR") {
        let env_dir = PathBuf::from(env_dir);
        if env_dir != default_dir && !dirs.contains(&env_dir) {
            dirs.push(env_dir);
        }
    }
    dirs.sort();
    dirs.insert(0, default_dir);
    dirs
}

fn short_labels(accounts: &mut [Account]) {
    let local_part = |a: &Account| -> String {
        a.email
            .as_deref()
            .and_then(|e| e.split('@').next())
            .map(|s| s.to_string())
            .unwrap_or_else(|| {
                a.config_dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("?")
                    .trim_start_matches(".claude")
                    .trim_start_matches(['-', '_', '.'])
                    .to_string()
            })
    };
    let locals: Vec<String> = accounts.iter().map(local_part).collect();
    let initials: Vec<String> = locals
        .iter()
        .map(|l| l.chars().next().map(|c| c.to_string()).unwrap_or_default())
        .collect();
    let is_unique = initials.iter().collect::<HashSet<_>>().len() == initials.len();
    for (i, account) in accounts.iter_mut().enumerate() {
        account.short = if is_unique { initials[i].clone() } else { locals[i].clone() };
    }
}

fn discover_accounts() -> Vec<(Account, Option<String>)> {
    let home = match dirs::home_dir() {
        Some(h) => h,
        None => return Vec::new(),
    };
    let default_dir = home.join(".claude");

    let mut found: Vec<(Account, Option<String>)> = candidate_config_dirs(&home)
        .into_iter()
        .filter_map(|config_dir| {
            let is_default = config_dir == default_dir;
            let account = Account {
                id: config_dir.to_string_lossy().to_string(),
                email: read_email(&home, &config_dir, is_default),
                short: String::new(),
                keychain_service: keychain_service_for(&config_dir, is_default),
                config_dir,
            };
            let token = read_token(&account)?;
            Some((account, Some(token)))
        })
        .collect();

    if found.is_empty() {
        found.push((
            Account {
                id: default_dir.to_string_lossy().to_string(),
                email: read_email(&home, &default_dir, true),
                short: String::new(),
                keychain_service: keychain_service_for(&default_dir, true),
                config_dir: default_dir,
            },
            None,
        ));
    }

    let mut accounts: Vec<Account> = found.iter().map(|(a, _)| a.clone()).collect();
    short_labels(&mut accounts);
    found
        .into_iter()
        .zip(accounts)
        .map(|((_, token), account)| (account, token))
        .collect()
}

// ---- API polling ----

async fn poll_usage(token: &str, client: &reqwest::Client) -> Result<UsageData, String> {
    let body = serde_json::json!({
        "model": "claude-haiku-4-5-20251001",
        "max_tokens": 1,
        "messages": [{"role": "user", "content": "hi"}]
    });

    let resp = client
        .post("https://api.anthropic.com/v1/messages")
        .header("anthropic-version", "2023-06-01")
        .header("anthropic-beta", "oauth-2025-04-20")
        .header("Content-Type", "application/json")
        .header("User-Agent", "claude-code/2.1.5")
        .header("Authorization", format!("Bearer {}", token))
        .json(&body)
        .send()
        .await
        .map_err(|e| e.to_string())?;

    let status = resp.status();
    let headers = resp.headers().clone();

    let hdr = |name: &str| -> String {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string()
    };

    let pct = |name: &str| -> Option<i32> {
        let v: f64 = hdr(name).parse().ok()?;
        Some((v * 100.0).round() as i32)
    };

    let reset_iso = |name: &str| -> Option<String> {
        let v: f64 = hdr(name).parse().ok()?;
        let secs = v as i64;
        DateTime::from_timestamp(secs, 0).map(|dt: DateTime<Utc>| dt.to_rfc3339())
    };

    let error = if status.as_u16() >= 400 {
        Some(format!("API returned {}", status.as_u16()))
    } else {
        None
    };

    Ok(UsageData {
        session: LimitInfo {
            pct: pct("anthropic-ratelimit-unified-5h-utilization"),
            reset_at: reset_iso("anthropic-ratelimit-unified-5h-reset"),
            status: {
                let s = hdr("anthropic-ratelimit-unified-5h-status");
                if s.is_empty() { "normal".to_string() } else { s }
            },
        },
        weekly: LimitInfo {
            pct: pct("anthropic-ratelimit-unified-7d-utilization"),
            reset_at: reset_iso("anthropic-ratelimit-unified-7d-reset"),
            status: {
                let s = hdr("anthropic-ratelimit-unified-7d-status");
                if s.is_empty() { "normal".to_string() } else { s }
            },
        },
        overage: LimitInfo {
            pct: pct("anthropic-ratelimit-unified-overage-utilization"),
            reset_at: reset_iso("anthropic-ratelimit-unified-overage-reset"),
            status: {
                let s = hdr("anthropic-ratelimit-unified-overage-status");
                if s.is_empty() { "allowed".to_string() } else { s }
            },
        },
        fallback: FallbackInfo {
            available: hdr("anthropic-ratelimit-unified-fallback") == "available",
            pct: {
                let v: f64 = hdr("anthropic-ratelimit-unified-fallback-percentage")
                    .parse()
                    .unwrap_or(0.0);
                (v * 100.0).round() as i32
            },
        },
        updated_at: Utc::now().to_rfc3339(),
        error,
    })
}

// ---- fetch_and_cache ----

fn empty_usage(error: Option<String>) -> UsageData {
    UsageData {
        session: LimitInfo { pct: None, reset_at: None, status: "normal".to_string() },
        weekly: LimitInfo { pct: None, reset_at: None, status: "normal".to_string() },
        overage: LimitInfo { pct: None, reset_at: None, status: "allowed".to_string() },
        fallback: FallbackInfo { available: false, pct: 0 },
        updated_at: Utc::now().to_rfc3339(),
        error,
    }
}

fn tray_tooltip(results: &[AccountUsage]) -> String {
    let pct = |p: Option<i32>| p.map(|p| format!("{}%", p)).unwrap_or_else(|| "–".to_string());
    results
        .iter()
        .map(|r| {
            format!(
                "{}: 5h {} · 7d {}",
                r.account.email.as_deref().unwrap_or(&r.account.short),
                pct(r.usage.session.pct),
                pct(r.usage.weekly.pct)
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

// ---- Tray rings (macOS) ----

#[cfg(target_os = "macos")]
struct Canvas {
    w: u32,
    h: u32,
    premultiplied: Vec<[f32; 4]>,
}

#[cfg(target_os = "macos")]
impl Canvas {
    fn new(w: u32, h: u32) -> Self {
        Canvas { w, h, premultiplied: vec![[0.0; 4]; (w * h) as usize] }
    }

    fn blend(&mut self, x: i32, y: i32, rgb: [f32; 3], alpha: f32) {
        if x < 0 || y < 0 || x >= self.w as i32 || y >= self.h as i32 || alpha <= 0.0 {
            return;
        }
        let px = &mut self.premultiplied[(y as u32 * self.w + x as u32) as usize];
        let a = alpha.min(1.0);
        for c in 0..3 {
            px[c] = rgb[c] * a + px[c] * (1.0 - a);
        }
        px[3] = a + px[3] * (1.0 - a);
    }

    fn fill(&mut self, rgb: [f32; 3], alpha: f32, bbox: (f32, f32, f32, f32), inside: impl Fn(f32, f32) -> bool) {
        const SS: i32 = 4;
        let (x0, y0, x1, y1) = bbox;
        for y in (y0.floor() as i32)..(y1.ceil() as i32) {
            for x in (x0.floor() as i32)..(x1.ceil() as i32) {
                let mut hits = 0;
                for sy in 0..SS {
                    for sx in 0..SS {
                        let fx = x as f32 + (sx as f32 + 0.5) / SS as f32;
                        let fy = y as f32 + (sy as f32 + 0.5) / SS as f32;
                        if inside(fx, fy) {
                            hits += 1;
                        }
                    }
                }
                self.blend(x, y, rgb, alpha * hits as f32 / (SS * SS) as f32);
            }
        }
    }

    fn pill(&mut self, x0: f32, x1: f32, rgb: [f32; 3], alpha: f32) {
        let h = self.h as f32;
        let r = h / 2.0;
        self.fill(rgb, alpha, (x0, 0.0, x1, h), |x, y| {
            let cx = x.clamp(x0 + r, x1 - r);
            (x - cx).powi(2) + (y - r).powi(2) <= r * r
        });
    }

    fn ring(&mut self, cx: f32, cy: f32, r_out: f32, r_in: f32, fraction: f32, rgb: [f32; 3], alpha: f32) {
        let bbox = (cx - r_out, cy - r_out, cx + r_out, cy + r_out);
        self.fill(rgb, alpha, bbox, |x, y| {
            let (dx, dy) = (x - cx, y - cy);
            let d = (dx * dx + dy * dy).sqrt();
            if d < r_in || d > r_out {
                return false;
            }
            let angle = dx.atan2(-dy).rem_euclid(std::f32::consts::TAU);
            angle / std::f32::consts::TAU <= fraction
        });
    }

    fn text(&mut self, font: &ab_glyph::FontVec, ch: char, size: f32, cx: f32, cy: f32, rgb: [f32; 3], alpha: f32) {
        use ab_glyph::{point, Font};
        let id = font.glyph_id(ch);
        let probe = match font.outline_glyph(id.with_scale_and_position(size, point(0.0, 0.0))) {
            Some(g) => g.px_bounds(),
            None => return,
        };
        let origin = point(
            cx - (probe.min.x + probe.width() / 2.0),
            cy - (probe.min.y + probe.height() / 2.0),
        );
        if let Some(glyph) = font.outline_glyph(id.with_scale_and_position(size, origin)) {
            let b = glyph.px_bounds();
            glyph.draw(|x, y, coverage| {
                self.blend(b.min.x as i32 + x as i32, b.min.y as i32 + y as i32, rgb, alpha * coverage);
            });
        }
    }

    fn into_rgba8(self) -> Vec<u8> {
        self.premultiplied
            .iter()
            .flat_map(|[r, g, b, a]| {
                let un = |c: f32| if *a > 0.0 { (c / a * 255.0).round().clamp(0.0, 255.0) as u8 } else { 0 };
                [un(*r), un(*g), un(*b), (a * 255.0).round() as u8]
            })
            .collect()
    }
}

#[cfg(target_os = "macos")]
fn tray_font() -> Option<&'static ab_glyph::FontVec> {
    use ab_glyph::VariableFont;
    static FONT: std::sync::OnceLock<Option<ab_glyph::FontVec>> = std::sync::OnceLock::new();
    FONT.get_or_init(|| {
        let bytes = std::fs::read("/System/Library/Fonts/SFNSRounded.ttf")
            .or_else(|_| std::fs::read("/System/Library/Fonts/SFNS.ttf"))
            .ok()?;
        let mut font = ab_glyph::FontVec::try_from_vec(bytes).ok()?;
        font.set_variation(b"wght", 700.0);
        Some(font)
    })
    .as_ref()
}

// Same thresholds and colours as pctTier() in frontend/index.html.
#[cfg(target_os = "macos")]
fn tier_rgb(pct: i32) -> [f32; 3] {
    let hex = match pct {
        p if p >= 90 => 0xff453a,
        p if p >= 70 => 0xff9f0a,
        p if p >= 40 => 0xffd60a,
        _ => 0x30d158,
    };
    [
        ((hex >> 16) & 0xff) as f32 / 255.0,
        ((hex >> 8) & 0xff) as f32 / 255.0,
        (hex & 0xff) as f32 / 255.0,
    ]
}

#[cfg(target_os = "macos")]
fn tray_rings_image(results: &[AccountUsage]) -> tauri::image::Image<'static> {
    const H: f32 = 36.0;
    const PAD: f32 = 4.0;
    const LETTER_W: f32 = 16.0;
    const RING_D: f32 = 28.0;
    const RING_W: f32 = 4.0;
    const GAP: f32 = 3.0;
    const PILL_GAP: f32 = 8.0;
    const PILL_RGB: [f32; 3] = [0.11, 0.11, 0.118];
    const WHITE: [f32; 3] = [1.0, 1.0, 1.0];

    let show_letters = results.len() > 1;
    let pill_w = PAD
        + if show_letters { LETTER_W + GAP } else { 0.0 }
        + RING_D * 2.0
        + GAP
        + PAD;
    let total_w = (pill_w * results.len() as f32 + PILL_GAP * (results.len().max(1) - 1) as f32).ceil();
    let mut canvas = Canvas::new(total_w as u32, H as u32);
    let font = tray_font();

    for (i, r) in results.iter().enumerate() {
        let x0 = i as f32 * (pill_w + PILL_GAP);
        canvas.pill(x0, x0 + pill_w, PILL_RGB, 0.88);
        let mut x = x0 + PAD;

        if show_letters {
            if let (Some(font), Some(ch)) = (font, r.account.short.chars().next()) {
                canvas.text(font, ch, 21.0, x + LETTER_W / 2.0 + 1.0, H / 2.0, WHITE, 0.85);
            }
            x += LETTER_W + GAP;
        }

        for (digit, pct) in [('5', r.usage.session.pct), ('7', r.usage.weekly.pct)] {
            let (cx, cy) = (x + RING_D / 2.0, H / 2.0);
            let (r_out, r_in) = (RING_D / 2.0, RING_D / 2.0 - RING_W);
            canvas.ring(cx, cy, r_out, r_in, 1.0, WHITE, 0.2);
            if let Some(p) = pct {
                canvas.ring(cx, cy, r_out, r_in, p.clamp(0, 100) as f32 / 100.0, tier_rgb(p), 1.0);
            }
            if let Some(font) = font {
                canvas.text(font, digit, 15.0, cx, cy, WHITE, if pct.is_some() { 0.9 } else { 0.4 });
            }
            x += RING_D + GAP;
        }
    }

    let (w, h) = (canvas.w, canvas.h);
    tauri::image::Image::new_owned(canvas.into_rgba8(), w, h)
}

async fn fetch_and_cache(app: &AppHandle) {
    let state = app.state::<AppState>();
    let accounts = tokio::task::spawn_blocking(discover_accounts)
        .await
        .unwrap_or_default();
    let previous = state.cached_data.lock().unwrap().clone().unwrap_or_default();

    let mut results: Vec<AccountUsage> = Vec::new();
    for (account, token) in accounts {
        let usage = match token {
            None => empty_usage(Some(
                "No Claude Code token found: is Claude Code installed and signed in?".to_string(),
            )),
            Some(t) => match poll_usage(&t, &state.client).await {
                Ok(data) => data,
                Err(e) => {
                    let base = previous
                        .iter()
                        .find(|p| p.account.id == account.id)
                        .map(|p| p.usage.clone())
                        .unwrap_or_else(|| empty_usage(None));
                    UsageData {
                        error: Some(e),
                        updated_at: Utc::now().to_rfc3339(),
                        ..base
                    }
                }
            },
        };
        results.push(AccountUsage { account, usage });
    }

    if let Some(tray) = app.tray_by_id("main") {
        let _ = tray.set_tooltip(Some(&tray_tooltip(&results)));
        #[cfg(target_os = "macos")]
        {
            let _ = tray.set_icon(Some(tray_rings_image(&results)));
            let _ = tray.set_icon_as_template(false);
            let _ = tray.set_title(Some(""));
        }
    }

    let is_visible = app
        .get_webview_window("main")
        .map(|w| w.is_visible().unwrap_or(false))
        .unwrap_or(false);

    *state.cached_data.lock().unwrap() = Some(results);

    if is_visible {
        let _ = app.emit("refresh", ());
    }
}

// ---- Analytics ----

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn compute_analytics(config_dir: &Path, days: i32) -> Option<AnalyticsData> {
    let base = config_dir.join("projects");

    if !base.exists() {
        return None;
    }

    let now_ms = now_unix_ms();
    let cutoff = now_ms.saturating_sub(days as u64 * 86_400_000);

    let mut by_project: HashMap<String, TokenStats> = HashMap::new();
    let mut by_branch: HashMap<String, TokenStats> = HashMap::new();
    let mut by_hour: Vec<i64> = vec![0; 24];
    let mut by_day: HashMap<String, i64> = HashMap::new();
    let mut by_tool: HashMap<String, i64> = HashMap::new();
    let mut by_skill: HashMap<String, i64> = HashMap::new();
    let mut seen_leafs: HashSet<String> = HashSet::new();

    let dirs_iter = match std::fs::read_dir(&base) {
        Ok(d) => d,
        Err(_) => return None,
    };

    for dir_entry in dirs_iter.flatten() {
        let dir_path = dir_entry.path();
        if !dir_path.is_dir() {
            continue;
        }

        let files_iter = match std::fs::read_dir(&dir_path) {
            Ok(f) => f,
            Err(_) => continue,
        };

        for file_entry in files_iter.flatten() {
            let file_path = file_entry.path();
            let ext = file_path.extension().and_then(|e| e.to_str()).unwrap_or("");
            if ext != "jsonl" {
                continue;
            }

            // Skip files older than cutoff based on mtime
            if let Ok(meta) = std::fs::metadata(&file_path) {
                if let Ok(modified) = meta.modified() {
                    let mtime_ms = modified
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as u64;
                    if mtime_ms < cutoff {
                        continue;
                    }
                }
            }

            let text = match std::fs::read_to_string(&file_path) {
                Ok(t) => t,
                Err(_) => continue,
            };

            let lines: Vec<&str> = text.lines().collect();

            // First pass: build uuid→timestamp map
            let mut uuid_ts: HashMap<String, u64> = HashMap::new();
            for line in &lines {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                if let Ok(e) = serde_json::from_str::<serde_json::Value>(line) {
                    if let (Some(uuid), Some(ts_str)) = (
                        e.get("uuid").and_then(|v| v.as_str()),
                        e.get("timestamp").and_then(|v| v.as_str()),
                    ) {
                        if let Ok(dt) = DateTime::parse_from_rfc3339(ts_str) {
                            uuid_ts.insert(uuid.to_string(), dt.timestamp_millis() as u64);
                        }
                    }
                }
            }

            let skill_re_prefix = "/";

            // Second pass: process entries
            for line in &lines {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let e: serde_json::Value = match serde_json::from_str(line) {
                    Ok(v) => v,
                    Err(_) => continue,
                };

                let entry_type = e.get("type").and_then(|v| v.as_str()).unwrap_or("");

                if entry_type == "last-prompt" {
                    if let Some(leaf_uuid) = e.get("leafUuid").and_then(|v| v.as_str()) {
                        let ts = uuid_ts.get(leaf_uuid).copied();
                        if let Some(t) = ts {
                            if t < cutoff {
                                continue;
                            }
                        }
                        let last_prompt = e
                            .get("lastPrompt")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .trim_start();
                        if last_prompt.starts_with(skill_re_prefix) && last_prompt.len() > 1 {
                            let rest = &last_prompt[1..];
                            let skill_name: &str = rest
                                .split(|c: char| c == '/' || c.is_whitespace())
                                .next()
                                .unwrap_or("");
                            if !skill_name.is_empty() && !seen_leafs.contains(leaf_uuid) {
                                seen_leafs.insert(leaf_uuid.to_string());
                                *by_skill.entry(skill_name.to_string()).or_insert(0) += 1;
                            }
                        }
                    }
                    continue;
                }

                if entry_type != "assistant" {
                    continue;
                }

                let ts_str = match e.get("timestamp").and_then(|v| v.as_str()) {
                    Some(s) => s,
                    None => continue,
                };

                let dt = match DateTime::parse_from_rfc3339(ts_str) {
                    Ok(d) => d,
                    Err(_) => continue,
                };
                let ts_ms = dt.timestamp_millis() as u64;
                if ts_ms < cutoff {
                    continue;
                }

                let project = e
                    .get("cwd")
                    .and_then(|v| v.as_str())
                    .and_then(|p| std::path::Path::new(p).file_name())
                    .and_then(|n| n.to_str())
                    .unwrap_or("unknown")
                    .to_string();

                let branch = e
                    .get("gitBranch")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown")
                    .to_string();

                if let Some(usage) = e.get("message").and_then(|m| m.get("usage")) {
                    let input = usage.get("input_tokens").and_then(|v| v.as_i64()).unwrap_or(0)
                        + usage
                            .get("cache_creation_input_tokens")
                            .and_then(|v| v.as_i64())
                            .unwrap_or(0)
                        + usage
                            .get("cache_read_input_tokens")
                            .and_then(|v| v.as_i64())
                            .unwrap_or(0);
                    let output = usage
                        .get("output_tokens")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0);

                    let proj_entry = by_project.entry(project).or_default();
                    proj_entry.input += input;
                    proj_entry.output += output;

                    let branch_entry = by_branch.entry(branch).or_default();
                    branch_entry.input += input;
                    branch_entry.output += output;

                    let hour = dt.naive_local().time().hour() as usize;
                    if hour < 24 {
                        by_hour[hour] += output;
                    }

                    let day = dt.format("%Y-%m-%d").to_string();
                    *by_day.entry(day).or_insert(0) += output;
                }

                if let Some(content) = e
                    .get("message")
                    .and_then(|m| m.get("content"))
                    .and_then(|c| c.as_array())
                {
                    for block in content {
                        if block.get("type").and_then(|v| v.as_str()) == Some("tool_use") {
                            if let Some(name) = block.get("name").and_then(|v| v.as_str()) {
                                *by_tool.entry(name.to_string()).or_insert(0) += 1;
                            }
                        }
                    }
                }
            }
        }
    }

    Some(AnalyticsData {
        by_project,
        by_branch,
        by_hour,
        by_day,
        by_tool,
        by_skill,
        days,
    })
}

// ---- Tauri commands ----

#[tauri::command]
async fn get_usage(state: State<'_, AppState>) -> Result<Option<Vec<AccountUsage>>, String> {
    Ok(state.cached_data.lock().unwrap().clone())
}

#[tauri::command]
async fn refresh_now(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<Option<Vec<AccountUsage>>, String> {
    fetch_and_cache(&app).await;
    Ok(state.cached_data.lock().unwrap().clone())
}

#[tauri::command]
async fn get_analytics(
    state: State<'_, AppState>,
    account_id: String,
    days: Option<i32>,
) -> Result<Option<AnalyticsData>, String> {
    let days = days.unwrap_or(30);
    let config_dir = state
        .cached_data
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|list| list.iter().find(|a| a.account.id == account_id))
        .map(|a| a.account.config_dir.clone())
        .ok_or_else(|| "Unknown account".to_string())?;
    let cache_key = (account_id, days);
    let cache_ttl_secs: u64 = 5 * 60;
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    {
        let cache = state.analytics_cache.lock().unwrap();
        if let Some((data, cached_at)) = cache.get(&cache_key) {
            if now_secs.saturating_sub(*cached_at) < cache_ttl_secs {
                return Ok(Some(data.clone()));
            }
        }
    }

    let result = tokio::task::spawn_blocking(move || compute_analytics(&config_dir, days))
        .await
        .map_err(|e| e.to_string())?;

    if let Some(ref data) = result {
        state
            .analytics_cache
            .lock()
            .unwrap()
            .insert(cache_key, (data.clone(), now_secs));
    }

    Ok(result)
}

#[tauri::command]
async fn set_height(app: AppHandle, height: f64) -> Result<(), String> {
    if let Some(win) = app.get_webview_window("main") {
        let current_size = win.inner_size().map_err(|e| e.to_string())?;
        let scale = win.scale_factor().map_err(|e| e.to_string())?;
        let logical_width = current_size.width as f64 / scale;
        win.set_size(tauri::Size::Logical(tauri::LogicalSize {
            width: logical_width,
            height,
        }))
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
async fn quit(app: AppHandle) -> Result<(), String> {
    app.exit(0);
    Ok(())
}

// ---- run() ----

pub fn run() {
    tauri::Builder::default()
        .manage(AppState {
            cached_data: Mutex::new(None),
            analytics_cache: Mutex::new(HashMap::new()),
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(20))
                .build()
                .expect("failed to build reqwest client"),
        })
        .setup(|app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            let tray_builder = tauri::tray::TrayIconBuilder::with_id("main")
                .icon(create_tray_icon());

            // set_title / icon_as_template are macOS-only in Tauri's tray API
            #[cfg(target_os = "macos")]
            let tray_builder = tray_builder.icon_as_template(true).title(" –");

            let tray = tray_builder.on_tray_icon_event(move |tray, event| {
                    if let tauri::tray::TrayIconEvent::Click {
                        button: tauri::tray::MouseButton::Left,
                        button_state: tauri::tray::MouseButtonState::Up,
                        position,
                        ..
                    } = event
                    {
                        let app = tray.app_handle();
                        if let Some(win) = app.get_webview_window("main") {
                            if win.is_visible().unwrap_or(false) {
                                let _ = win.hide();
                            } else {
                                let scale = win.scale_factor().unwrap_or(1.0);
                                let win_h = win.outer_size()
                                    .map(|s| s.height as f64)
                                    .unwrap_or(600.0);
                                let win_w = win.outer_size()
                                    .map(|s| s.width as f64)
                                    .unwrap_or(380.0);

                                // Find the vertical midpoint of the screen the tray is on,
                                // so we can tell whether the tray bar is at the top (macOS)
                                // or the bottom (Windows/Linux taskbar).
                                let screen_mid_y = win.primary_monitor()
                                    .ok()
                                    .flatten()
                                    .map(|m| {
                                        m.position().y as f64 + m.size().height as f64 / 2.0
                                    })
                                    .unwrap_or(500.0);

                                let lx = position.x / scale - win_w / (2.0 * scale);
                                let ly = if position.y < screen_mid_y {
                                    // Tray at top — show window below (macOS)
                                    position.y / scale + 10.0
                                } else {
                                    // Tray at bottom — show window above (Windows/Linux)
                                    (position.y - win_h) / scale - 10.0
                                };

                                let _ = win.set_position(tauri::Position::Logical(
                                    tauri::LogicalPosition { x: lx, y: ly },
                                ));
                                let _ = win.show();
                                let _ = win.set_focus();
                                let _ = app.emit("refresh", ());
                            }
                        }
                    }
                })
                .build(app)?;

            drop(tray);

            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                fetch_and_cache(&handle).await;
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                    fetch_and_cache(&handle).await;
                }
            });

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_usage,
            refresh_now,
            get_analytics,
            set_height,
            quit
        ])
        .run(tauri::generate_context!())
        .expect("error running app");
}

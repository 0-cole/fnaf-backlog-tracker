use crate::games::{Game, Status};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub const DEFAULT_OWNER: &str = "0-cole";
pub const DEFAULT_REPO: &str = "fnaf-backlog-saves";
pub const DEFAULT_BRANCH: &str = "main";
pub const DEFAULT_FILE_PATH: &str = "fnaf_backlog_state.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistedState {
    pub games: Vec<Game>,
    pub separate_played_section: bool,
    #[serde(default)]
    pub saved_at_ms: u64,
    #[serde(default)]
    pub deleted_custom_ids: HashMap<String, u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncConfig {
    pub owner: String,
    pub repo: String,
    pub branch: String,
    pub file_path: String,
    #[serde(default)]
    pub token: String,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            owner: DEFAULT_OWNER.to_string(),
            repo: DEFAULT_REPO.to_string(),
            branch: DEFAULT_BRANCH.to_string(),
            file_path: DEFAULT_FILE_PATH.to_string(),
            token: String::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct MergeResult {
    pub merged: PersistedState,
    pub pulled_game_updates: usize,
    pub pushed_game_updates: usize,
    pub needs_push: bool,
}

#[derive(Debug, Clone)]
pub struct SyncOutcome {
    pub merged: PersistedState,
    pub pulled_game_updates: usize,
    pub summary: String,
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn sync_config_path() -> PathBuf {
    if let Ok(mut exe) = std::env::current_exe() {
        exe.pop();
        exe.push("github_sync.json");
        return exe;
    }
    PathBuf::from("github_sync.json")
}

pub fn load_or_create_sync_config() -> SyncConfig {
    let path = sync_config_path();
    if let Ok(raw) = std::fs::read_to_string(&path) {
        if let Ok(cfg) = serde_json::from_str::<SyncConfig>(&raw) {
            return cfg;
        }
    }
    let cfg = SyncConfig::default();
    if let Ok(json) = serde_json::to_string_pretty(&cfg) {
        let _ = std::fs::write(&path, json);
    }
    cfg
}

fn resolve_github_token(cfg: &SyncConfig) -> Result<String, String> {
    if !cfg.token.trim().is_empty() {
        return Ok(cfg.token.trim().to_string());
    }
    for env_key in ["GITHUB_TOKEN", "GH_TOKEN"] {
        if let Ok(val) = std::env::var(env_key) {
            if !val.trim().is_empty() {
                return Ok(val.trim().to_string());
            }
        }
    }
    let mut cmd = Command::new("gh");
    cmd.args(["auth", "token"]);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    if let Ok(out) = cmd.output() {
        if out.status.success() {
            let tok = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !tok.is_empty() {
                return Ok(tok);
            }
        }
    }
    Err(
        "No GitHub token found. Add your PAT to github_sync.json or run 'gh auth login'."
            .to_string(),
    )
}

/// Smart 2-way merge:
/// 1. Prioritizes the most recent save file (`saved_at_ms`) for global preferences & timestamp ties.
/// 2. Compares per-game timestamps (`status_updated_at`, `priority_updated_at`) so:
///    - If either side dropped, played, undropped, or unmarked a game more recently, that change wins.
///    - Untouched games (timestamp 0) inherit whichever side modified them.
/// 3. Respects `deleted_custom_ids` tombstones so deleted custom games stay deleted.
pub fn merge_states(local: &PersistedState, remote: &PersistedState) -> MergeResult {
    let remote_is_newer = remote.saved_at_ms > local.saved_at_ms;

    // Merge deletion tombstones (keep latest deletion timestamp per id)
    let mut deleted_custom_ids = local.deleted_custom_ids.clone();
    for (id, &ts) in &remote.deleted_custom_ids {
        deleted_custom_ids
            .entry(id.clone())
            .and_modify(|e| {
                if ts > *e {
                    *e = ts;
                }
            })
            .or_insert(ts);
    }

    let local_map: HashMap<&str, &Game> = local.games.iter().map(|g| (g.id.as_str(), g)).collect();
    let remote_map: HashMap<&str, &Game> =
        remote.games.iter().map(|g| (g.id.as_str(), g)).collect();

    // Preserve ordering from the more recent save file first, then append any unique games from the other
    let (primary, secondary) = if remote_is_newer {
        (&remote.games, &local.games)
    } else {
        (&local.games, &remote.games)
    };

    let mut seen: HashSet<String> = HashSet::new();
    let mut ordered_ids: Vec<String> =
        Vec::with_capacity(local.games.len().max(remote.games.len()));
    for g in primary.iter().chain(secondary.iter()) {
        if seen.insert(g.id.clone()) {
            ordered_ids.push(g.id.clone());
        }
    }

    let mut merged_games: Vec<Game> = Vec::with_capacity(ordered_ids.len());
    let mut pulled_game_updates = 0usize;
    let mut pushed_game_updates = 0usize;

    for id in ordered_ids {
        let loc = local_map.get(id.as_str()).copied();
        let rem = remote_map.get(id.as_str()).copied();

        let created_ts = loc
            .map(|g| g.created_at)
            .unwrap_or(0)
            .max(rem.map(|g| g.created_at).unwrap_or(0));

        if let Some(&del_ts) = deleted_custom_ids.get(&id) {
            if del_ts >= created_ts {
                if loc.is_some() && rem.is_none() {
                    pulled_game_updates += 1;
                } else if rem.is_some() && loc.is_none() {
                    pushed_game_updates += 1;
                }
                continue;
            }
        }

        match (loc, rem) {
            (Some(l), Some(r)) => {
                let mut m = if remote_is_newer {
                    r.clone()
                } else {
                    l.clone()
                };

                // Keep non-empty direct_url and effort if either side has it
                if m.direct_url.is_none() {
                    m.direct_url = l.direct_url.clone().or_else(|| r.direct_url.clone());
                }
                if m.effort.is_empty() {
                    if !l.effort.is_empty() {
                        m.effort = l.effort.clone();
                    } else if !r.effort.is_empty() {
                        m.effort = r.effort.clone();
                    }
                }

                // Per-game status: most recent change wins; ties go to most recent save file
                let use_remote_status = if r.status_updated_at != l.status_updated_at {
                    r.status_updated_at > l.status_updated_at
                } else {
                    remote_is_newer
                };
                if use_remote_status {
                    m.status = r.status;
                    m.status_updated_at = r.status_updated_at;
                } else {
                    m.status = l.status;
                    m.status_updated_at = l.status_updated_at;
                }

                // Per-game priority & rank: most recent change wins; ties go to most recent save file
                let use_remote_prio = if r.priority_updated_at != l.priority_updated_at {
                    r.priority_updated_at > l.priority_updated_at
                } else {
                    remote_is_newer
                };
                if use_remote_prio {
                    m.priority = r.priority;
                    m.priority_rank = r.priority_rank;
                    m.priority_updated_at = r.priority_updated_at;
                } else {
                    m.priority = l.priority;
                    m.priority_rank = l.priority_rank;
                    m.priority_updated_at = l.priority_updated_at;
                }

                if m.status != l.status
                    || m.priority != l.priority
                    || m.priority_rank != l.priority_rank
                {
                    pulled_game_updates += 1;
                }
                if m.status != r.status
                    || m.priority != r.priority
                    || m.priority_rank != r.priority_rank
                {
                    pushed_game_updates += 1;
                }

                merged_games.push(m);
            }
            (Some(l), None) => {
                pushed_game_updates += 1;
                merged_games.push(l.clone());
            }
            (None, Some(r)) => {
                pulled_game_updates += 1;
                merged_games.push(r.clone());
            }
            (None, None) => {}
        }
    }

    normalize_priority_ranks(&mut merged_games);

    let separate_played_section = if remote_is_newer {
        remote.separate_played_section
    } else {
        local.separate_played_section
    };

    let pref_differs_from_remote = separate_played_section != remote.separate_played_section;
    let tombstones_differ = deleted_custom_ids != remote.deleted_custom_ids;
    let needs_push = pushed_game_updates > 0 || pref_differs_from_remote || tombstones_differ;

    let saved_at_ms = if needs_push {
        now_ms().max(local.saved_at_ms).max(remote.saved_at_ms)
    } else {
        local.saved_at_ms.max(remote.saved_at_ms)
    };

    MergeResult {
        merged: PersistedState {
            games: merged_games,
            separate_played_section,
            saved_at_ms,
            deleted_custom_ids,
        },
        pulled_game_updates,
        pushed_game_updates,
        needs_push,
    }
}

pub fn normalize_priority_ranks(games: &mut [Game]) {
    let mut prio_indices: Vec<usize> = games
        .iter()
        .enumerate()
        .filter(|(_, g)| g.priority && g.status == Status::Todo)
        .map(|(i, _)| i)
        .collect();
    prio_indices.sort_by_key(|&i| (games[i].priority_rank, games[i].title.clone()));
    for (rank_idx, &gi) in prio_indices.iter().enumerate() {
        games[gi].priority_rank = (rank_idx as u32) + 1;
    }
}

#[derive(Deserialize)]
struct GithubContentsGet {
    sha: String,
    content: String,
}

#[derive(Serialize)]
struct GithubContentsPut<'a> {
    message: String,
    content: String,
    branch: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    sha: Option<String>,
}

fn curl_request(
    method: &str,
    url: &str,
    token: &str,
    body_json: Option<&str>,
) -> Result<(u16, String), String> {
    curl_request_accept(method, url, token, body_json, "application/vnd.github+json")
}

fn curl_request_accept(
    method: &str,
    url: &str,
    token: &str,
    body_json: Option<&str>,
    accept: &str,
) -> Result<(u16, String), String> {
    let mut cmd = Command::new("curl.exe");
    cmd.args([
        "-sS",
        "--max-time",
        "60",
        "-X",
        method,
        "-H",
        &format!("Accept: {accept}"),
        "-H",
        "X-GitHub-Api-Version: 2022-11-28",
        "-H",
        "User-Agent: fnaf-backlog-tracker",
        "-H",
        &format!("Authorization: Bearer {token}"),
    ]);
    if body_json.is_some() {
        cmd.args([
            "-H",
            "Content-Type: application/json",
            "--data-binary",
            "@-",
        ]);
        cmd.stdin(Stdio::piped());
    }
    cmd.args(["-w", "\n%{http_code}", url]);
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to run curl.exe: {e}"))?;

    if let Some(body) = body_json {
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(body.as_bytes())
                .map_err(|e| format!("Failed to write request body: {e}"))?;
        }
    }

    let output = child
        .wait_with_output()
        .map_err(|e| format!("curl.exe failed: {e}"))?;

    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if err.is_empty() {
            format!("Network error (exit {})", output.status)
        } else {
            err
        });
    }

    let raw = String::from_utf8_lossy(&output.stdout).to_string();
    let (body_part, code_part) = raw
        .rsplit_once('\n')
        .ok_or_else(|| "Unexpected HTTP response from GitHub".to_string())?;
    let status: u16 = code_part
        .trim()
        .parse()
        .map_err(|_| format!("Invalid HTTP status: {}", code_part.trim()))?;
    Ok((status, body_part.to_string()))
}

fn host_label() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "PC".to_string())
}

pub fn sync_with_github(local: PersistedState) -> Result<SyncOutcome, String> {
    let cfg = load_or_create_sync_config();
    let token = resolve_github_token(&cfg)?;

    let get_url = format!(
        "https://api.github.com/repos/{}/{}/contents/{}?ref={}",
        cfg.owner, cfg.repo, cfg.file_path, cfg.branch
    );
    let put_url = format!(
        "https://api.github.com/repos/{}/{}/contents/{}",
        cfg.owner, cfg.repo, cfg.file_path
    );

    // Retry once if GitHub returns 409 Conflict (concurrent push from another PC)
    for attempt in 0..2 {
        let (status, body) = curl_request("GET", &get_url, &token, None)?;

        match status {
            404 => {
                // First-ever push to empty repo
                let mut initial = local.clone();
                if initial.saved_at_ms == 0 {
                    initial.saved_at_ms = now_ms();
                }
                let json = serde_json::to_string_pretty(&initial)
                    .map_err(|e| format!("Serialize error: {e}"))?;
                let payload = GithubContentsPut {
                    message: format!("Initial backlog sync ({})", host_label()),
                    content: base64_encode(json.as_bytes()),
                    branch: &cfg.branch,
                    sha: None,
                };
                let payload_str =
                    serde_json::to_string(&payload).map_err(|e| format!("JSON error: {e}"))?;
                let (put_status, put_body) =
                    curl_request("PUT", &put_url, &token, Some(&payload_str))?;
                if put_status == 200 || put_status == 201 {
                    return Ok(SyncOutcome {
                        merged: initial,
                        pulled_game_updates: 0,
                        summary: "Uploaded initial save to GitHub".to_string(),
                    });
                }
                if put_status == 409 && attempt == 0 {
                    continue;
                }
                return Err(format!(
                    "GitHub upload failed (HTTP {put_status}): {put_body}"
                ));
            }
            200 => {
                let gh_file: GithubContentsGet = serde_json::from_str(&body)
                    .map_err(|e| format!("Failed to parse GitHub metadata: {e}"))?;
                let decoded_bytes = if gh_file.content.trim().is_empty() {
                    // File is >1 MB: the contents API omits the body, so fetch it raw.
                    let (raw_status, raw_body) = curl_request_accept(
                        "GET",
                        &get_url,
                        &token,
                        None,
                        "application/vnd.github.raw",
                    )?;
                    if raw_status != 200 {
                        return Err(format!("GitHub raw download failed (HTTP {raw_status})"));
                    }
                    raw_body.into_bytes()
                } else {
                    base64_decode(&gh_file.content)
                        .map_err(|e| format!("Base64 decode failed: {e}"))?
                };
                let remote: PersistedState = serde_json::from_slice(&decoded_bytes)
                    .map_err(|e| format!("Invalid remote save JSON: {e}"))?;

                let merge = merge_states(&local, &remote);

                if merge.needs_push {
                    let json = serde_json::to_string_pretty(&merge.merged)
                        .map_err(|e| format!("Serialize error: {e}"))?;
                    let payload = GithubContentsPut {
                        message: format!(
                            "Sync backlog ({}: +{} changes)",
                            host_label(),
                            merge.pushed_game_updates
                        ),
                        content: base64_encode(json.as_bytes()),
                        branch: &cfg.branch,
                        sha: Some(gh_file.sha),
                    };
                    let payload_str =
                        serde_json::to_string(&payload).map_err(|e| format!("JSON error: {e}"))?;
                    let (put_status, put_body) =
                        curl_request("PUT", &put_url, &token, Some(&payload_str))?;
                    if put_status == 200 || put_status == 201 {
                        let summary = if merge.pulled_game_updates > 0 {
                            format!(
                                "Synced: pulled {} & pushed {} update(s)",
                                merge.pulled_game_updates, merge.pushed_game_updates
                            )
                        } else {
                            format!(
                                "Synced: pushed {} update(s) to GitHub",
                                merge.pushed_game_updates.max(1)
                            )
                        };
                        return Ok(SyncOutcome {
                            merged: merge.merged,
                            pulled_game_updates: merge.pulled_game_updates,
                            summary,
                        });
                    }
                    if put_status == 409 && attempt == 0 {
                        continue;
                    }
                    return Err(format!(
                        "GitHub push failed (HTTP {put_status}): {put_body}"
                    ));
                }

                let summary = if merge.pulled_game_updates > 0 {
                    format!(
                        "Synced: pulled {} update(s) from GitHub",
                        merge.pulled_game_updates
                    )
                } else {
                    "Up to date with GitHub".to_string()
                };
                return Ok(SyncOutcome {
                    merged: merge.merged,
                    pulled_game_updates: merge.pulled_game_updates,
                    summary,
                });
            }
            401 | 403 => {
                return Err(format!(
                    "GitHub auth failed (HTTP {status}). Check token in github_sync.json or gh auth."
                ));
            }
            _ => {
                return Err(format!("GitHub API error (HTTP {status}): {body}"));
            }
        }
    }

    Err("GitHub sync conflict persisted after retry".to_string())
}

// --- Zero-dependency Base64 encoder/decoder for GitHub Contents API ---

const B64_TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;

        out.push(B64_TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(B64_TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64_TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn b64_val(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn base64_decode(input: &str) -> Result<Vec<u8>, String> {
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if clean.len() % 4 != 0 {
        return Err("Invalid base64 length".to_string());
    }
    let mut out = Vec::with_capacity((clean.len() / 4) * 3);
    for chunk in clean.chunks(4) {
        let a = b64_val(chunk[0]).ok_or_else(|| "Invalid base64 char".to_string())? as u32;
        let b = b64_val(chunk[1]).ok_or_else(|| "Invalid base64 char".to_string())? as u32;
        let c_pad = chunk[2] == b'=';
        let d_pad = chunk[3] == b'=';
        let c = if c_pad {
            0
        } else {
            b64_val(chunk[2]).ok_or_else(|| "Invalid base64 char".to_string())? as u32
        };
        let d = if d_pad {
            0
        } else {
            b64_val(chunk[3]).ok_or_else(|| "Invalid base64 char".to_string())? as u32
        };
        let triple = (a << 18) | (b << 12) | (c << 6) | d;
        out.push(((triple >> 16) & 0xFF) as u8);
        if !c_pad {
            out.push(((triple >> 8) & 0xFF) as u8);
        }
        if !d_pad {
            out.push((triple & 0xFF) as u8);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::games::Category;

    fn sample_game(id: &str, status: Status, status_ts: u64) -> Game {
        Game {
            id: id.to_string(),
            title: id.to_string(),
            creator: "Dev".to_string(),
            platform: "Game Jolt".to_string(),
            release: "Full Game".to_string(),
            category: Category::Favorites,
            youtubers: vec![],
            hook: "Hook".to_string(),
            status,
            priority: false,
            priority_rank: 0,
            is_demo: false,
            direct_url: None,
            effort: String::new(),
            status_updated_at: status_ts,
            priority_updated_at: 0,
            created_at: 0,
        }
    }

    #[test]
    fn remote_recent_drop_wins_over_untouched_local() {
        let local = PersistedState {
            games: vec![sample_game("g1", Status::Todo, 0)],
            separate_played_section: true,
            saved_at_ms: 2000, // local file saved later, but g1 untouched
            deleted_custom_ids: HashMap::new(),
        };
        let remote = PersistedState {
            games: vec![sample_game("g1", Status::Dropped, 1500)],
            separate_played_section: true,
            saved_at_ms: 1500,
            deleted_custom_ids: HashMap::new(),
        };
        let res = merge_states(&local, &remote);
        assert_eq!(res.merged.games[0].status, Status::Dropped);
        assert_eq!(res.pulled_game_updates, 1);
    }

    #[test]
    fn recent_undrop_wins_over_older_drop() {
        let local = PersistedState {
            games: vec![sample_game("g1", Status::Todo, 3000)], // undropped at 3000
            separate_played_section: true,
            saved_at_ms: 3000,
            deleted_custom_ids: HashMap::new(),
        };
        let remote = PersistedState {
            games: vec![sample_game("g1", Status::Dropped, 1500)], // dropped earlier at 1500
            separate_played_section: true,
            saved_at_ms: 1500,
            deleted_custom_ids: HashMap::new(),
        };
        let res = merge_states(&local, &remote);
        assert_eq!(res.merged.games[0].status, Status::Todo);
        assert!(res.needs_push);
    }

    #[test]
    fn base64_roundtrip() {
        let text = "{\"hello\": \"world\", \"n\": 123}\n";
        let enc = base64_encode(text.as_bytes());
        let dec = base64_decode(&format!("{}\n", enc)).unwrap();
        assert_eq!(String::from_utf8(dec).unwrap(), text);
    }
}

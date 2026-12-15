# FNAF Backlog Tracker (`fnaf-backlog-tracker`) Context

## Executive Summary & High-Level Objective
Native Windows desktop GUI built in Rust (`eframe` / `egui` 0.29 with `glow`) to manage a curated 2,800+ game FNAF fangame backlog with a reorderable **Priority Queue**, unmistakable non-text visual status indicators (**Played**, **Priority**, **To-Do**, **Dropped**), effort-level & Free-Roam filtering, a 3D arcade drum **Random Game Picker**, 1-click browser lookup links, and JSON persistence. Also includes a companion Syncthing transfer bundle (`C:\Users\cdbla\Documents\Antigravity Playground\FNAF-Transfer`) containing *Freddy's: Reanimated* (`freddys-r-v1-0-2.exe`) and a per-PC hardware-ID save generator (`restore_save.ps1` -> Night 3, Name `Cole`).

---

## Critical Architecture & Invariants
1. **Rust Toolchain & Custom Linker Setup (`coleslaptop`)**:
   - `cargo`/`rustc` (`1.99.1`) live in `%USERPROFILE%\.cargo\bin` (not in default PATH).
   - Visual Studio 18 (`2026` Community) has `link.exe`, `dumpbin.exe`, and `lib.exe` at `C:\Program Files\Microsoft Visual Studio\18\Community\VC\Tools\MSVC\14.52.37025\bin\Hostx64\x64`, and lacks Windows 10 SDK `.lib` files (`NETFXSDK` only).
   - `.cargo\config.toml` points `linker` to VS 18 `link.exe` and links against synthesized System32 Win32/UCRT import libraries in `winlibs\` (`30` `.lib` files including `msimg32.lib` and `winspool.lib`). Keep `.cargo\config.toml` and `winlibs\` intact when rebuilding on `coleslaptop`.
2. **GUI, Persistence & Private GitHub Cloud Sync (`src/main.rs`, `src/games.rs`, `src/sync.rs`)**:
   - Pure vector icons drawn via `egui::Painter` (checkmarks, stars, X circles, left accent stripes, segmented progress bar) to avoid missing-glyph tofu boxes.
   - Browser links launch cleanly via `rundll32 url.dll,FileProtocolHandler <url>` with `CREATE_NO_WINDOW`.
   - Local state saves/loads automatically to `fnaf_backlog_state.json` next to `fnaf-backlog-tracker.exe` with per-game timestamps (`status_updated_at`, `priority_updated_at`, `created_at`), file timestamp (`saved_at_ms`), and `deleted_custom_ids` tombstones.
   - Cloud sync (`src/sync.rs`) pulls, smart-merges (file-level recency + per-game LWW timestamps so recent drops, undrops, unmarks, and priority edits always win), and pushes to private GitHub repo `0-cole/fnaf-backlog-saves` (`fnaf_backlog_state.json`) using Windows `curl.exe` + pure-Rust Base64 (zero extra crates).
   - Auto-syncs on app startup, every 5 minutes in the background, and on manual **Sync** button click. Auth reads `github_sync.json` (`token` field), `GITHUB_TOKEN`/`GH_TOKEN`, or falls back to `gh auth token`.
3. **Syncthing PC Handoff (`FNAF-Transfer`)**:
   - Transfer directory: `C:\Users\cdbla\Documents\Antigravity Playground\FNAF-Transfer`
   - *Freddy's: Reanimated* (`Damned Esta`) encrypts `main.cfg` using `OS.get_unique_id()` (`GetCurrentHwProfileW`); `restore_save.ps1` re-encrypts Night 3 / `"Cole"` on the target PC using pure .NET AES-ECB CFB-128.

---

## Recent Modifications & Verified State
- `Cargo.toml` (`v0.3.2`), `src/games.rs`, `src/sync.rs`, `src/main.rs` merged `origin/main` (`v0.3.1`) with local cloud-sync work, passed all unit tests (`3/3`), and compiled cleanly in release mode -> `target\release\fnaf-backlog-tracker.exe` (copied to `FNAF-Transfer\`).
- Created private GitHub repo `0-cole/fnaf-backlog-saves` and verified live cloud sync upload of `fnaf_backlog_state.json`.
- Debug trace verified `STEP1: main start`, `STEP2: BacklogApp::new`, `STEP3: first update()`.
- `restore_save.ps1` generated `main.cfg` (220 bytes) and `settingsfile.cfg` (140 bytes) locally and passed `Cryptodome` AES-256-CFB-128 decryption + MD5 validation.
- Syncthing folder `antigravity-playground` scanned (`state=idle`, `errors=0`), awaiting Desktop PC (`C5NQTSZ`) sharing acceptance for `coleslaptop` (`SW23URD`).

---

## Immediate Next Steps
- On Desktop PC (`DESKTOP-I98GCSO`), complete Syncthing pairing/sharing for `antigravity-playground` with `coleslaptop` (`SW23URD-TD4OGPK-HWNZKW7-4GWZR6Q-EZW6LJH-JY6TD7T-3OV76NX-VAJQMAB`) and run `FNAF-Transfer\setup_on_pc.bat`.
- Whenever future edits are made to the Rust app on `coleslaptop`, rebuild via `cargo build --release` (with `%USERPROFILE%\.cargo\bin` on PATH) and copy the updated `fnaf-backlog-tracker.exe` to `FNAF-Transfer\`.

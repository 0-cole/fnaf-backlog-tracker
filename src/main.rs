#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod games;
mod sync;

use eframe::egui::{self, Color32, Margin, Pos2, Rect, RichText, Rounding, Sense, Stroke, Vec2};
use games::{default_games, imscared_easter_egg, Category, Game, Status};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use sync::{PersistedState, SyncOutcome};

const AUTO_SYNC_INTERVAL: Duration = Duration::from_secs(300); // 5 minutes

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ViewFilter {
    All,
    Priority,
    Todo,
    Played,
    Dropped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlatformFilter {
    All,
    GameJolt,
    ItchIo,
    Steam,
}

impl PlatformFilter {
    fn label(self) -> &'static str {
        match self {
            PlatformFilter::All => "All Platforms",
            PlatformFilter::GameJolt => "Game Jolt",
            PlatformFilter::ItchIo => "itch.io",
            PlatformFilter::Steam => "Steam",
        }
    }

    fn matches(self, platform: &str) -> bool {
        match self {
            PlatformFilter::All => true,
            PlatformFilter::GameJolt => platform.contains("Game Jolt"),
            PlatformFilter::ItchIo => platform.contains("itch.io"),
            PlatformFilter::Steam => platform.contains("Steam"),
        }
    }
}

#[derive(Debug, Clone)]
enum UndoAction {
    StatusChange {
        id: String,
        prev: Status,
    },
    PriorityToggle {
        id: String,
        prev: bool,
        prev_rank: u32,
    },
}

enum CardAction {
    SetStatus(String, Status),
    TogglePriority(String),
    MovePriority(String, i32), // -1 up, +1 down
    OpenUrl(String),
    DeleteCustom(String),
}

struct SpinnerState {
    pool: Vec<usize>,
    wheel_pos: f32,
    wheel_vel: f32,
    lever_pull: f32,
    dragging_lever: bool,
    spinning: bool,
    landed: bool,
    last_frame: Instant,
}

struct BacklogApp {
    games: Vec<Game>,
    view_filter: ViewFilter,
    category_filters: Vec<Category>,
    platform_filter: PlatformFilter,
    effort_filters: Vec<&'static str>,
    search: String,
    separate_played_section: bool,
    render_limit: usize,

    show_add_panel: bool,
    new_title: String,
    new_creator: String,
    new_platform: String,
    new_category: Category,
    new_effort: String,
    new_hook: String,
    new_url: String,
    new_priority: bool,

    toast: Option<(String, Instant)>,
    last_undo: Option<UndoAction>,
    confirm_reset: bool,
    spinner: Option<SpinnerState>,
    secret_buf: String,
    remote_rx: Option<std::sync::mpsc::Receiver<Vec<Game>>>,
    saved_at_ms: u64,
    deleted_custom_ids: HashMap<String, u64>,
    sync_rx: Option<mpsc::Receiver<Result<SyncOutcome, String>>>,
    sync_in_flight: bool,
    sync_manual_toast: bool,
    last_sync_attempt: Instant,
    last_sync_ok: Option<Instant>,
    last_sync_summary: String,
    last_sync_error: Option<String>,
    dirty_since_sync: bool,
}

impl BacklogApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        configure_theme(&cc.egui_ctx);
        let loaded = load_state();
        let mut merged_new = false;
        let (mut games, separate_played_section, saved_at_ms, deleted_custom_ids) = match loaded {
            Some(st) if !st.games.is_empty() => (
                st.games,
                st.separate_played_section,
                st.saved_at_ms,
                st.deleted_custom_ids,
            ),
            _ => (default_games(), true, 0, HashMap::new()),
        };
        let before_dedup = games.len();
        games
            .retain(|g| g.id != "bondees-barnyard-safety-violation" && g.id != "project-frostbite");
        if games.len() != before_dedup {
            merged_new = true;
        }
        for def in default_games() {
            if let Some(existing) = games.iter_mut().find(|g| g.id == def.id) {
                if existing.effort.is_empty() && !def.effort.is_empty() {
                    existing.effort = def.effort.clone();
                    merged_new = true;
                }
                if existing.direct_url.is_none() && def.direct_url.is_some() {
                    existing.direct_url = def.direct_url;
                    merged_new = true;
                }
                if def.category == Category::Freeroam && existing.category != Category::Freeroam {
                    existing.category = Category::Freeroam;
                    merged_new = true;
                }
            } else {
                games.push(def);
                merged_new = true;
            }
        }

        let (tx, rx) = std::sync::mpsc::channel();
        let ctx_clone = cc.egui_ctx.clone();
        std::thread::spawn(move || {
            if let Some(remote_games) = fetch_remote_catalog() {
                if tx.send(remote_games).is_ok() {
                    ctx_clone.request_repaint();
                }
            }
        });

        let mut app = Self {
            games,
            view_filter: ViewFilter::All,
            category_filters: Vec::new(),
            platform_filter: PlatformFilter::All,
            effort_filters: Vec::new(),
            search: String::new(),
            separate_played_section,
            render_limit: 150,
            show_add_panel: false,
            new_title: String::new(),
            new_creator: String::new(),
            new_platform: "Game Jolt".to_string(),
            new_category: Category::Favorites,
            new_effort: String::new(),
            new_hook: String::new(),
            new_url: String::new(),
            new_priority: true,
            toast: None,
            last_undo: None,
            confirm_reset: false,
            spinner: None,
            secret_buf: String::new(),
            remote_rx: Some(rx),
            saved_at_ms,
            deleted_custom_ids,
            sync_rx: None,
            sync_in_flight: false,
            sync_manual_toast: false,
            last_sync_attempt: Instant::now(),
            last_sync_ok: None,
            last_sync_summary: "Starting GitHub sync...".to_string(),
            last_sync_error: None,
            dirty_since_sync: false,
        };
        app.normalize_priority_ranks();
        if merged_new {
            app.persist();
        }
        // Pull & merge from private GitHub repo on startup
        app.start_background_sync(false);
        app
    }

    fn merge_catalog(&mut self, catalog: Vec<Game>) -> usize {
        let mut added = 0;
        let mut changed = false;
        for def in catalog {
            if let Some(existing) = self.games.iter_mut().find(|g| g.id == def.id) {
                if existing.effort.is_empty() && !def.effort.is_empty() {
                    existing.effort = def.effort;
                    changed = true;
                }
                if existing.direct_url.is_none() && def.direct_url.is_some() {
                    existing.direct_url = def.direct_url;
                    changed = true;
                }
                if def.category == Category::Freeroam && existing.category != Category::Freeroam {
                    existing.category = Category::Freeroam;
                    changed = true;
                }
            } else {
                self.games.push(def);
                added += 1;
                changed = true;
            }
        }
        if changed {
            self.normalize_priority_ranks();
            self.persist();
        }
        added
    }

    fn snapshot_state(&self) -> PersistedState {
        PersistedState {
            games: self.games.clone(),
            separate_played_section: self.separate_played_section,
            saved_at_ms: self.saved_at_ms,
            deleted_custom_ids: self.deleted_custom_ids.clone(),
        }
    }

    fn start_background_sync(&mut self, manual: bool) {
        if self.sync_in_flight {
            return;
        }
        let snapshot = self.snapshot_state();
        let (tx, rx) = mpsc::channel();
        self.sync_rx = Some(rx);
        self.sync_in_flight = true;
        self.sync_manual_toast = manual;
        self.last_sync_attempt = Instant::now();
        self.last_sync_summary = "Syncing...".to_string();

        std::thread::spawn(move || {
            let res = sync::sync_with_github(snapshot);
            let _ = tx.send(res);
        });
    }

    fn poll_background_sync(&mut self) {
        let result = match &self.sync_rx {
            Some(rx) => match rx.try_recv() {
                Ok(res) => Some(res),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => {
                    Some(Err("Sync worker disconnected unexpectedly".to_string()))
                }
            },
            None => None,
        };

        if let Some(res) = result {
            self.sync_rx = None;
            self.sync_in_flight = false;
            let manual = self.sync_manual_toast;
            self.sync_manual_toast = false;

            match res {
                Ok(outcome) => {
                    // Re-merge with current in-memory state so any clicks made while syncing are preserved
                    let live = self.snapshot_state();
                    let final_merge = sync::merge_states(&live, &outcome.merged);
                    self.games = final_merge.merged.games;
                    self.separate_played_section = final_merge.merged.separate_played_section;
                    self.saved_at_ms = final_merge.merged.saved_at_ms;
                    self.deleted_custom_ids = final_merge.merged.deleted_custom_ids;
                    self.normalize_priority_ranks();
                    self.write_state_file();

                    self.last_sync_ok = Some(Instant::now());
                    self.last_sync_error = None;
                    self.last_sync_summary = outcome.summary.clone();
                    self.dirty_since_sync = final_merge.needs_push;

                    if outcome.pulled_game_updates > 0 || manual {
                        self.set_toast(outcome.summary);
                    }
                }
                Err(err) => {
                    self.last_sync_error = Some(err.clone());
                    self.last_sync_summary = "Sync error".to_string();
                    if manual {
                        self.set_toast(format!("GitHub sync failed: {err}"));
                    }
                }
            }
        }
    }

    fn normalize_priority_ranks(&mut self) {
        sync::normalize_priority_ranks(&mut self.games);
    }

    fn write_state_file(&self) {
        let st = self.snapshot_state();
        if let Ok(json) = serde_json::to_string_pretty(&st) {
            let _ = std::fs::write(state_file_path(), json);
        }
    }

    fn persist(&mut self) {
        self.saved_at_ms = sync::now_ms();
        self.dirty_since_sync = true;
        self.write_state_file();
    }

    fn set_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now()));
    }

    fn next_priority_rank(&self) -> u32 {
        self.games
            .iter()
            .filter(|g| g.priority && g.status == Status::Todo)
            .map(|g| g.priority_rank)
            .max()
            .unwrap_or(0)
            + 1
    }

    fn apply_actions(&mut self, actions: Vec<CardAction>) {
        if actions.is_empty() {
            return;
        }
        let mut changed = false;
        for action in actions {
            match action {
                CardAction::SetStatus(id, new_status) => {
                    let next_rank = self.next_priority_rank();
                    if let Some(g) = self.games.iter_mut().find(|g| g.id == id) {
                        if g.status != new_status {
                            let prev = g.status;
                            let title = g.title.clone();
                            let now = sync::now_ms();
                            g.status = new_status;
                            g.status_updated_at = now;
                            if new_status == Status::Todo && g.priority && g.priority_rank == 0 {
                                g.priority_rank = next_rank;
                                g.priority_updated_at = now;
                            }
                            self.last_undo = Some(UndoAction::StatusChange { id, prev });
                            let label = match new_status {
                                Status::Played => "Moved to Played Vault",
                                Status::Todo => "Moved to To-Do",
                                Status::Dropped => "Moved to Dropped",
                            };
                            self.set_toast(format!("{title} -> {label}"));
                            changed = true;
                        }
                    }
                }
                CardAction::TogglePriority(id) => {
                    let next_rank = self.next_priority_rank();
                    if let Some(g) = self.games.iter_mut().find(|g| g.id == id) {
                        let prev = g.priority;
                        let prev_rank = g.priority_rank;
                        let title = g.title.clone();
                        let now = sync::now_ms();
                        g.priority = !prev;
                        g.priority_updated_at = now;
                        if g.priority {
                            g.priority_rank = next_rank;
                            if g.status == Status::Dropped {
                                g.status = Status::Todo;
                                g.status_updated_at = now;
                            }
                            self.set_toast(format!("{title} pinned to Priority Queue"));
                        } else {
                            g.priority_rank = 0;
                            self.set_toast(format!("{title} removed from Priority Queue"));
                        }
                        self.last_undo = Some(UndoAction::PriorityToggle {
                            id,
                            prev,
                            prev_rank,
                        });
                        changed = true;
                    }
                }
                CardAction::MovePriority(id, dir) => {
                    self.normalize_priority_ranks();
                    let mut prio_indices: Vec<usize> = self
                        .games
                        .iter()
                        .enumerate()
                        .filter(|(_, g)| g.priority && g.status == Status::Todo)
                        .map(|(i, _)| i)
                        .collect();
                    prio_indices.sort_by_key(|&i| {
                        (self.games[i].priority_rank, self.games[i].title.clone())
                    });
                    if let Some(pos) = prio_indices.iter().position(|&i| self.games[i].id == id) {
                        let swap_pos = if dir < 0 && pos > 0 {
                            Some(pos - 1)
                        } else if dir > 0 && pos + 1 < prio_indices.len() {
                            Some(pos + 1)
                        } else {
                            None
                        };
                        if let Some(sp) = swap_pos {
                            let a = prio_indices[pos];
                            let b = prio_indices[sp];
                            let now = sync::now_ms();
                            let ra = self.games[a].priority_rank;
                            self.games[a].priority_rank = self.games[b].priority_rank;
                            self.games[b].priority_rank = ra;
                            self.games[a].priority_updated_at = now;
                            self.games[b].priority_updated_at = now;
                            changed = true;
                        }
                    }
                }
                CardAction::OpenUrl(url) => {
                    open_url(&url);
                }
                CardAction::DeleteCustom(id) => {
                    let before = self.games.len();
                    self.games.retain(|g| g.id != id);
                    if self.games.len() != before {
                        self.deleted_custom_ids.insert(id, sync::now_ms());
                        self.last_undo = None;
                        self.set_toast("Removed custom game");
                        changed = true;
                    }
                }
            }
        }
        if changed {
            self.normalize_priority_ranks();
            self.persist();
        }
    }

    fn apply_undo(&mut self) {
        if let Some(undo) = self.last_undo.take() {
            let now = sync::now_ms();
            match undo {
                UndoAction::StatusChange { id, prev } => {
                    if let Some(g) = self.games.iter_mut().find(|g| g.id == id) {
                        g.status = prev;
                        g.status_updated_at = now;
                    }
                }
                UndoAction::PriorityToggle {
                    id,
                    prev,
                    prev_rank,
                } => {
                    if let Some(g) = self.games.iter_mut().find(|g| g.id == id) {
                        g.priority = prev;
                        g.priority_rank = prev_rank;
                        g.priority_updated_at = now;
                    }
                }
            }
            self.normalize_priority_ranks();
            self.toast = None;
            self.persist();
        }
    }

    fn matches_filters(&self, g: &Game) -> bool {
        let q = self.search.trim().to_lowercase();
        self.matches_filters_q(g, &q)
    }

    fn matches_filters_q(&self, g: &Game, q: &str) -> bool {
        match self.view_filter {
            ViewFilter::All => {}
            ViewFilter::Priority => {
                if !g.priority || g.status != Status::Todo {
                    return false;
                }
            }
            ViewFilter::Todo => {
                if g.status != Status::Todo {
                    return false;
                }
            }
            ViewFilter::Played => {
                if g.status != Status::Played {
                    return false;
                }
            }
            ViewFilter::Dropped => {
                if g.status != Status::Dropped {
                    return false;
                }
            }
        }
        if !self.category_filters.is_empty() && !self.category_filters.contains(&g.category) {
            return false;
        }
        if !self.platform_filter.matches(&g.platform) {
            return false;
        }
        if !self.effort_filters.is_empty() && !self.effort_filters.contains(&g.effort.as_str()) {
            return false;
        }
        if !q.is_empty() {
            let hit = g.title.to_lowercase().contains(q)
                || g.creator.to_lowercase().contains(q)
                || g.platform.to_lowercase().contains(q)
                || g.hook.to_lowercase().contains(q)
                || g.youtubers.iter().any(|y| y.to_lowercase().contains(q));
            if !hit {
                return false;
            }
        }
        true
    }

    fn start_spinner(&mut self) {
        let mut pool: Vec<usize> = self
            .games
            .iter()
            .enumerate()
            .filter(|(_, g)| {
                self.matches_filters(g)
                    && g.category != Category::SoonToRelease
                    && (self.view_filter != ViewFilter::All || g.status == Status::Todo)
            })
            .map(|(i, _)| i)
            .collect();

        if pool.is_empty() {
            pool = self
                .games
                .iter()
                .enumerate()
                .filter(|(_, g)| self.matches_filters(g) && g.category != Category::SoonToRelease)
                .map(|(i, _)| i)
                .collect();
        }

        if pool.is_empty() {
            self.set_toast("No games match the current filters to spin!");
            return;
        }

        let mut seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9_7F4A_7C15)
            ^ (pool.len() as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        if seed == 0 {
            seed = 0x1234_5678_9ABC_DEF0;
        }
        // Shuffle pool so adjacent wheel panels are a fun random mix
        for i in (1..pool.len()).rev() {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let j = (seed as usize) % (i + 1);
            pool.swap(i, j);
        }

        self.spinner = Some(SpinnerState {
            pool,
            wheel_pos: 0.0,
            wheel_vel: 26.0,
            lever_pull: 0.0,
            dragging_lever: false,
            spinning: true,
            landed: false,
            last_frame: Instant::now(),
        });
    }
}

impl BacklogApp {
    fn check_secret_code(&mut self, ctx: &egui::Context) {
        let typed = ctx.input(|i| {
            if !i.focused {
                return String::new();
            }
            let mut s = String::new();
            for ev in &i.events {
                if let egui::Event::Text(t) = ev {
                    s.push_str(t);
                }
            }
            s
        });
        if typed.is_empty() {
            return;
        }
        for ch in typed.chars() {
            if ch.is_ascii_alphabetic() {
                self.secret_buf.push(ch.to_ascii_lowercase());
            }
        }
        if self.secret_buf.len() > 32 {
            let drain = self.secret_buf.len() - 16;
            self.secret_buf.drain(..drain);
        }
        if self.secret_buf.ends_with("imscared") {
            self.secret_buf.clear();
            if !self.games.iter().any(|g| g.id == "imscared") {
                let mut egg = imscared_easter_egg();
                egg.created_at = sync::now_ms();
                self.games.push(egg);
                self.normalize_priority_ranks();
                self.persist();
                self.set_toast("White Face: \"I know you're in here...\" (IMSCARED unlocked!)");
            } else {
                self.set_toast("White Face: \"You already let me in.\"");
            }
        }
    }
}

impl eframe::App for BacklogApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if let Some(rx) = &self.remote_rx {
            match rx.try_recv() {
                Ok(remote_games) => {
                    self.remote_rx = None;
                    let added = self.merge_catalog(remote_games);
                    if added > 0 {
                        self.set_toast(format!("Synced {added} new game(s) from GitHub"));
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.remote_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        self.poll_background_sync();
        if !self.sync_in_flight && self.last_sync_attempt.elapsed() >= AUTO_SYNC_INTERVAL {
            self.start_background_sync(false);
        }
        // Keep the 5-minute background auto-sync timer alive even when idle
        ctx.request_repaint_after(Duration::from_secs(if self.sync_in_flight {
            1
        } else {
            15
        }));
        self.check_secret_code(ctx);
        if let Some((_, ts)) = &self.toast {
            if ts.elapsed() > Duration::from_secs(5) {
                self.toast = None;
            }
        }

        // Top Panel: Dashboard, Progress Bar, Filters, Add Game
        egui::TopBottomPanel::top("header_panel")
            .frame(egui::Frame {
                fill: Color32::from_rgb(18, 21, 28),
                inner_margin: Margin::symmetric(18.0, 14.0),
                stroke: Stroke::new(1.0_f32, Color32::from_rgb(42, 48, 60)),
                ..Default::default()
            })
            .show(ctx, |ui| {
                // Row 1: Title + Top Buttons
                ui.horizontal_wrapped(|ui| {
                    ui.heading(
                        RichText::new("FNAF Fangame Priority & Backlog Tracker")
                            .size(21.0)
                            .strong()
                            .color(Color32::from_rgb(243, 245, 249)),
                    );
                    ui.add_space(6.0);
                    let badge = egui::Frame {
                        fill: Color32::from_rgb(32, 37, 48),
                        rounding: Rounding::same(12.0),
                        inner_margin: Margin::symmetric(10.0, 3.0),
                        stroke: Stroke::new(1.0_f32, Color32::from_rgb(56, 64, 82)),
                        ..Default::default()
                    };
                    badge.show(ui, |ui| {
                        ui.label(
                            RichText::new(format!("{} Games", self.games.len()))
                                .size(12.0)
                                .color(Color32::from_rgb(185, 194, 210)),
                        );
                    });

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if self.confirm_reset {
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("Confirm Reset").color(Color32::WHITE),
                                    )
                                    .fill(Color32::from_rgb(190, 45, 65)),
                                )
                                .clicked()
                            {
                                let now = sync::now_ms();
                                self.games = default_games();
                                for g in &mut self.games {
                                    g.status_updated_at = now;
                                    g.priority_updated_at = now;
                                }
                                self.deleted_custom_ids.clear();
                                self.separate_played_section = true;
                                self.confirm_reset = false;
                                self.last_undo = None;
                                self.persist();
                                self.set_toast("Reset backlog to defaults");
                            }
                            if ui.button("Cancel").clicked() {
                                self.confirm_reset = false;
                            }
                        } else if ui.button("Reset Defaults").clicked() {
                            self.confirm_reset = true;
                        }

                        let layout_label = if self.separate_played_section {
                            "Layout: Separate Played Vault"
                        } else {
                            "Layout: Keep Played Inline"
                        };
                        if ui.button(layout_label).clicked() {
                            self.separate_played_section = !self.separate_played_section;
                            self.persist();
                        }

                        let add_btn = egui::Button::new(
                            RichText::new(if self.show_add_panel {
                                "Close Add Form"
                            } else {
                                "+ Add Game"
                            })
                            .strong()
                            .color(Color32::from_rgb(15, 23, 20)),
                        )
                        .fill(Color32::from_rgb(245, 185, 66));
                        if ui.add(add_btn).clicked() {
                            self.show_add_panel = !self.show_add_panel;
                        }

                        let rand_btn = egui::Button::new(
                            RichText::new("Random Pick").strong().color(Color32::WHITE),
                        )
                        .fill(Color32::from_rgb(124, 58, 237));
                        if ui
                            .add(rand_btn)
                            .on_hover_text(
                                "Spin & pick a random game matching your current filters",
                            )
                            .clicked()
                        {
                            self.start_spinner();
                        }

                        // GitHub Private Repo Sync button + live status indicator
                        let (sync_text, sync_fill, sync_text_col) = if self.sync_in_flight {
                            (
                                "Syncing...".to_string(),
                                Color32::from_rgb(30, 58, 95),
                                Color32::from_rgb(147, 197, 253),
                            )
                        } else if self.last_sync_error.is_some() {
                            (
                                "Sync Error (Retry)".to_string(),
                                Color32::from_rgb(90, 28, 38),
                                Color32::from_rgb(253, 164, 175),
                            )
                        } else if let Some(ok_ts) = self.last_sync_ok {
                            let mins = ok_ts.elapsed().as_secs() / 60;
                            let age = if mins == 0 {
                                "just now".to_string()
                            } else {
                                format!("{mins}m ago")
                            };
                            (
                                format!("Sync ({age})"),
                                Color32::from_rgb(20, 56, 48),
                                Color32::from_rgb(110, 231, 183),
                            )
                        } else {
                            (
                                "Sync Now".to_string(),
                                Color32::from_rgb(32, 39, 52),
                                Color32::from_rgb(203, 213, 225),
                            )
                        };

                        let sync_btn = egui::Button::new(
                            RichText::new(sync_text)
                                .size(12.0)
                                .strong()
                                .color(sync_text_col),
                        )
                        .fill(sync_fill)
                        .rounding(Rounding::same(6.0));
                        let sync_resp = ui.add_enabled(!self.sync_in_flight, sync_btn);
                        if sync_resp.clicked() {
                            self.start_background_sync(true);
                        }
                        let hover_tip = if let Some(err) = &self.last_sync_error {
                            format!(
                                "GitHub Sync Error: {err}\nConfig: {}",
                                sync::sync_config_path().display()
                            )
                        } else {
                            format!(
                                "{}\nAuto-syncs every 5 min with private repo {}/{}.",
                                self.last_sync_summary,
                                sync::DEFAULT_OWNER,
                                sync::DEFAULT_REPO
                            )
                        };
                        sync_resp.on_hover_text(hover_tip);
                    });
                });

                ui.add_space(10.0);

                // Row 2: Segmented Visual Progress Bar
                let total = self.games.len().max(1) as f32;
                let played_count = self
                    .games
                    .iter()
                    .filter(|g| g.status == Status::Played)
                    .count();
                let prio_count = self
                    .games
                    .iter()
                    .filter(|g| g.status == Status::Todo && g.priority)
                    .count();
                let todo_full_count = self
                    .games
                    .iter()
                    .filter(|g| g.status == Status::Todo && !g.priority && !g.is_demo)
                    .count();
                let todo_demo_count = self
                    .games
                    .iter()
                    .filter(|g| g.status == Status::Todo && !g.priority && g.is_demo)
                    .count();
                let dropped_count = self
                    .games
                    .iter()
                    .filter(|g| g.status == Status::Dropped)
                    .count();

                let todo_total = prio_count + todo_full_count + todo_demo_count;
                let active_total = played_count + todo_total;
                let pct = if active_total > 0 {
                    ((played_count as f32 / active_total as f32) * 100.0).round() as usize
                } else {
                    0
                };

                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "Completion: {pct}% ({played_count}/{active_total})"
                        ))
                        .size(13.0)
                        .strong()
                        .color(Color32::from_rgb(52, 211, 153)),
                    );
                    ui.add_space(14.0);
                    paint_legend_dot(ui, Color32::from_rgb(16, 185, 129), "Played");
                    paint_legend_dot(ui, Color32::from_rgb(245, 185, 66), "Priority");
                    paint_legend_dot(ui, Color32::from_rgb(217, 119, 6), "To Play");
                    paint_legend_dot(ui, Color32::from_rgb(6, 182, 212), "Demos");
                    paint_legend_dot(ui, Color32::from_rgb(225, 29, 72), "Dropped");
                });

                ui.add_space(4.0);
                let bar_w = ui.available_width();
                let (bar_rect, _) = ui.allocate_exact_size(Vec2::new(bar_w, 12.0), Sense::hover());
                let painter = ui.painter();
                painter.rect_filled(bar_rect, Rounding::same(6.0), Color32::from_rgb(28, 33, 44));

                let segments = [
                    (played_count as f32 / total, Color32::from_rgb(16, 185, 129)),
                    (prio_count as f32 / total, Color32::from_rgb(245, 185, 66)),
                    (
                        todo_full_count as f32 / total,
                        Color32::from_rgb(217, 119, 6),
                    ),
                    (
                        todo_demo_count as f32 / total,
                        Color32::from_rgb(6, 182, 212),
                    ),
                    (dropped_count as f32 / total, Color32::from_rgb(225, 29, 72)),
                ];
                let mut x = bar_rect.left();
                for (frac, col) in segments {
                    if frac > 0.0 {
                        let w = (bar_rect.width() * frac).max(3.0);
                        let seg = Rect::from_min_max(
                            Pos2::new(x, bar_rect.top()),
                            Pos2::new((x + w).min(bar_rect.right()), bar_rect.bottom()),
                        );
                        painter.rect_filled(seg, Rounding::same(2.0), col);
                        x += w;
                    }
                }

                ui.add_space(10.0);

                // Row 3: Status Filter Tabs
                ui.horizontal_wrapped(|ui| {
                    let tabs = [
                        (
                            ViewFilter::All,
                            format!("All ({})", self.games.len()),
                            Color32::from_rgb(148, 163, 184),
                        ),
                        (
                            ViewFilter::Priority,
                            format!("Priority Queue ({prio_count})"),
                            Color32::from_rgb(245, 185, 66),
                        ),
                        (
                            ViewFilter::Todo,
                            format!("To Play ({todo_total})"),
                            Color32::from_rgb(217, 119, 6),
                        ),
                        (
                            ViewFilter::Played,
                            format!("Played Vault ({played_count})"),
                            Color32::from_rgb(16, 185, 129),
                        ),
                        (
                            ViewFilter::Dropped,
                            format!("Dropped ({dropped_count})"),
                            Color32::from_rgb(225, 29, 72),
                        ),
                    ];

                    for (vf, text, accent) in tabs {
                        let active = self.view_filter == vf;
                        let fill = if active {
                            accent.linear_multiply(0.28)
                        } else {
                            Color32::from_rgb(26, 30, 40)
                        };
                        let stroke = if active {
                            Stroke::new(1.5_f32, accent)
                        } else {
                            Stroke::new(1.0_f32, Color32::from_rgb(48, 55, 70))
                        };
                        let btn = egui::Button::new(RichText::new(text).size(13.0).strong().color(
                            if active {
                                Color32::WHITE
                            } else {
                                Color32::from_rgb(190, 198, 212)
                            },
                        ))
                        .fill(fill)
                        .stroke(stroke)
                        .rounding(Rounding::same(8.0));
                        if ui.add(btn).clicked() {
                            self.view_filter = vf;
                        }
                    }
                });

                ui.add_space(8.0);

                // Row 4: Search Box + Category + Platform Filters
                ui.horizontal_wrapped(|ui| {
                    let search_w = ui.available_width().min(300.0);
                    ui.add(
                        egui::TextEdit::singleline(&mut self.search)
                            .desired_width(search_w)
                            .hint_text(
                                "Search title, creator, mechanic, or YouTuber (3FS, Pastra...)",
                            ),
                    );
                    if !self.search.is_empty() && ui.button("Clear").clicked() {
                        self.search.clear();
                    }

                    ui.separator();

                    egui::ComboBox::from_id_salt("platform_combo")
                        .selected_text(self.platform_filter.label())
                        .show_ui(ui, |ui| {
                            for pf in [
                                PlatformFilter::All,
                                PlatformFilter::GameJolt,
                                PlatformFilter::ItchIo,
                                PlatformFilter::Steam,
                            ] {
                                ui.selectable_value(&mut self.platform_filter, pf, pf.label());
                            }
                        });

                    ui.separator();

                    let all_active = self.category_filters.is_empty();
                    if ui
                        .selectable_label(all_active, RichText::new("All Categories").size(12.5))
                        .clicked()
                    {
                        self.category_filters.clear();
                    }
                    for cat in Category::ALL {
                        let active = self.category_filters.contains(&cat);
                        if ui
                            .selectable_label(active, RichText::new(cat.short_label()).size(12.5))
                            .clicked()
                        {
                            if active {
                                self.category_filters.retain(|&c| c != cat);
                            } else {
                                self.category_filters.push(cat);
                            }
                        }
                    }
                    ui.separator();

                    let eff_all = self.effort_filters.is_empty();
                    if ui
                        .selectable_label(eff_all, RichText::new("Any Effort").size(12.5))
                        .clicked()
                    {
                        self.effort_filters.clear();
                    }
                    for (key, label) in [
                        ("high", "High Effort"),
                        ("medium", "Medium Effort"),
                        ("low", "Low Effort"),
                    ] {
                        let active = self.effort_filters.contains(&key);
                        if ui
                            .selectable_label(active, RichText::new(label).size(12.5))
                            .clicked()
                        {
                            if active {
                                self.effort_filters.retain(|&e| e != key);
                            } else {
                                self.effort_filters.push(key);
                            }
                        }
                    }
                });

                // Optional Row 5: Add Game Form
                if self.show_add_panel {
                    ui.add_space(10.0);
                    egui::Frame {
                        fill: Color32::from_rgb(24, 29, 39),
                        stroke: Stroke::new(1.0_f32, Color32::from_rgb(70, 80, 100)),
                        rounding: Rounding::same(10.0),
                        inner_margin: Margin::same(12.0),
                        ..Default::default()
                    }
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new("Add a Game to Your Backlog")
                                .strong()
                                .size(14.0),
                        );
                        ui.add_space(6.0);
                        ui.horizontal_wrapped(|ui| {
                            let avail = ui.available_width();
                            ui.add(
                                egui::TextEdit::singleline(&mut self.new_title)
                                    .desired_width(avail.min(210.0))
                                    .hint_text("Game Title *"),
                            );
                            ui.add(
                                egui::TextEdit::singleline(&mut self.new_creator)
                                    .desired_width(avail.min(140.0))
                                    .hint_text("Creator"),
                            );
                            egui::ComboBox::from_id_salt("new_platform_combo")
                                .selected_text(&self.new_platform)
                                .show_ui(ui, |ui| {
                                    for p in
                                        ["Game Jolt", "itch.io", "Game Jolt & itch.io", "Steam"]
                                    {
                                        ui.selectable_value(
                                            &mut self.new_platform,
                                            p.to_string(),
                                            p,
                                        );
                                    }
                                });
                            egui::ComboBox::from_id_salt("new_cat_combo")
                                .selected_text(self.new_category.short_label())
                                .show_ui(ui, |ui| {
                                    for c in Category::ALL {
                                        ui.selectable_value(
                                            &mut self.new_category,
                                            c,
                                            c.short_label(),
                                        );
                                    }
                                });
                            let eff_label = match self.new_effort.as_str() {
                                "low" => "Low Effort",
                                "medium" => "Medium Effort",
                                "high" => "High Effort",
                                _ => "Effort: Unset",
                            };
                            egui::ComboBox::from_id_salt("new_effort_combo")
                                .selected_text(eff_label)
                                .show_ui(ui, |ui| {
                                    for (val, label) in [
                                        ("", "Effort: Unset"),
                                        ("low", "Low Effort"),
                                        ("medium", "Medium Effort"),
                                        ("high", "High Effort"),
                                    ] {
                                        ui.selectable_value(
                                            &mut self.new_effort,
                                            val.to_string(),
                                            label,
                                        );
                                    }
                                });
                            ui.checkbox(&mut self.new_priority, "Pin as Priority");
                        });
                        ui.add_space(6.0);
                        ui.horizontal_wrapped(|ui| {
                            let avail = ui.available_width();
                            ui.add(
                                egui::TextEdit::singleline(&mut self.new_hook)
                                    .desired_width(avail.min(380.0))
                                    .hint_text("What makes it cool / unique?"),
                            );
                            ui.add(
                                egui::TextEdit::singleline(&mut self.new_url)
                                    .desired_width(avail.min(260.0))
                                    .hint_text("Direct URL (optional; auto-searches otherwise)"),
                            );
                            let submit_btn = egui::Button::new(
                                RichText::new("Save Game").strong().color(Color32::WHITE),
                            )
                            .fill(Color32::from_rgb(16, 185, 129));
                            if ui.add(submit_btn).clicked() && !self.new_title.trim().is_empty() {
                                let title = self.new_title.trim().to_string();
                                let rank = self.next_priority_rank();
                                let id = format!(
                                    "custom-{}",
                                    std::time::SystemTime::now()
                                        .duration_since(std::time::UNIX_EPOCH)
                                        .map(|d| d.as_millis())
                                        .unwrap_or(1)
                                );
                                let is_demo = self.new_category == Category::Demos;
                                let direct_url = if self.new_url.trim().is_empty() {
                                    None
                                } else {
                                    Some(self.new_url.trim().to_string())
                                };
                                let now = sync::now_ms();
                                let new_game = Game {
                                    effort: self.new_effort.clone(),
                                    id,
                                    title: title.clone(),
                                    creator: if self.new_creator.trim().is_empty() {
                                        "Indie Dev".to_string()
                                    } else {
                                        self.new_creator.trim().to_string()
                                    },
                                    platform: self.new_platform.clone(),
                                    release: if is_demo {
                                        "Playable Demo".to_string()
                                    } else {
                                        "Full Game".to_string()
                                    },
                                    category: self.new_category,
                                    youtubers: Vec::new(),
                                    hook: if self.new_hook.trim().is_empty() {
                                        "Added manually to backlog.".to_string()
                                    } else {
                                        self.new_hook.trim().to_string()
                                    },
                                    status: Status::Todo,
                                    priority: self.new_priority,
                                    priority_rank: if self.new_priority { rank } else { 0 },
                                    is_demo,
                                    direct_url,
                                    status_updated_at: now,
                                    priority_updated_at: now,
                                    created_at: now,
                                };
                                self.games.insert(0, new_game);
                                self.new_title.clear();
                                self.new_creator.clear();
                                self.new_effort.clear();
                                self.new_hook.clear();
                                self.new_url.clear();
                                self.show_add_panel = false;
                                self.persist();
                                self.set_toast(format!("Added '{title}' to backlog"));
                            }
                        });
                    });
                }
            });

        // Bottom Toast Bar (with Undo)
        if let Some((msg, _)) = self.toast.clone() {
            egui::TopBottomPanel::bottom("toast_bar")
                .frame(egui::Frame {
                    fill: Color32::from_rgb(24, 30, 40),
                    inner_margin: Margin::symmetric(18.0, 10.0),
                    stroke: Stroke::new(1.0_f32, Color32::from_rgb(52, 211, 153)),
                    ..Default::default()
                })
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(msg)
                                .size(13.5)
                                .strong()
                                .color(Color32::from_rgb(230, 244, 238)),
                        );
                        if self.last_undo.is_some()
                            && ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("Undo")
                                            .strong()
                                            .color(Color32::from_rgb(245, 185, 66)),
                                    )
                                    .fill(Color32::from_rgb(38, 44, 58)),
                                )
                                .clicked()
                        {
                            self.apply_undo();
                        }
                    });
                });
        }

        // Main Scrollable Backlog Content
        let mut pending_actions: Vec<CardAction> = Vec::new();
        egui::CentralPanel::default()
            .frame(egui::Frame {
                fill: Color32::from_rgb(13, 15, 20),
                inner_margin: Margin::symmetric(18.0, 14.0),
                ..Default::default()
            })
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let q = self.search.trim().to_lowercase();
                        let filtered: Vec<&Game> = self
                            .games
                            .iter()
                            .filter(|g| self.matches_filters_q(g, &q))
                            .collect();

                        if filtered.is_empty() {
                            ui.add_space(40.0);
                            ui.vertical_centered(|ui| {
                                ui.label(
                                    RichText::new("No games match your current filters.")
                                        .size(16.0)
                                        .strong(),
                                );
                                ui.label(
                                    RichText::new(
                                        "Try clearing your search or switching status tabs.",
                                    )
                                    .size(13.0)
                                    .color(Color32::from_rgb(148, 163, 184)),
                                );
                            });
                            return;
                        }

                        // 1. PRIORITY QUEUE SECTION (Pinned at Top when viewing All, Priority, or Todo)
                        if matches!(
                            self.view_filter,
                            ViewFilter::All | ViewFilter::Priority | ViewFilter::Todo
                        ) {
                            let mut prio_games: Vec<&Game> = filtered
                                .iter()
                                .copied()
                                .filter(|g| g.priority && g.status == Status::Todo)
                                .collect();
                            prio_games.sort_by_key(|g| (g.priority_rank, &g.title));

                            if !prio_games.is_empty() {
                                render_section_header(
                                    ui,
                                    "PRIORITY QUEUE (NEXT TO PLAY)",
                                    "Star any game below to pin it here, or use Up/Dn to order your queue",
                                    prio_games.len(),
                                    Color32::from_rgb(245, 185, 66),
                                );
                                let prio_len = prio_games.len();
                                for (idx, g) in prio_games.iter().enumerate() {
                                    render_game_card(
                                        ui,
                                        g,
                                        true,
                                        idx > 0,
                                        idx + 1 < prio_len,
                                        &mut pending_actions,
                                    );
                                    ui.add_space(7.0);
                                }
                                ui.add_space(14.0);
                            }
                        }

                        if self.view_filter == ViewFilter::Priority {
                            return;
                        }

                        let mut budget = self.render_limit;
                        let mut hidden_count: usize = 0;

                        if self.view_filter == ViewFilter::Played {
                            let played: Vec<&Game> = filtered
                                .iter()
                                .copied()
                                .filter(|g| g.status == Status::Played)
                                .collect();
                            render_section_header(
                                ui,
                                "PLAYED / COMPLETED VAULT",
                                "Green checkmark + emerald highlight means played. Click 'Move to To-Do' to restore.",
                                played.len(),
                                Color32::from_rgb(16, 185, 129),
                            );
                            let take = played.len().min(budget);
                            hidden_count += played.len() - take;
                            for g in &played[..take] {
                                render_game_card(ui, g, false, false, false, &mut pending_actions);
                                ui.add_space(7.0);
                            }
                            render_show_more_footer(ui, hidden_count, &mut self.render_limit);
                            return;
                        }

                        if self.view_filter == ViewFilter::Dropped {
                            let dropped: Vec<&Game> = filtered
                                .iter()
                                .copied()
                                .filter(|g| g.status == Status::Dropped)
                                .collect();
                            render_section_header(
                                ui,
                                "DROPPED / SKIPPED",
                                "Skipped games. Click 'Restore' anytime to put back into To-Do.",
                                dropped.len(),
                                Color32::from_rgb(225, 29, 72),
                            );
                            let take = dropped.len().min(budget);
                            hidden_count += dropped.len() - take;
                            for g in &dropped[..take] {
                                render_game_card(ui, g, false, false, false, &mut pending_actions);
                                ui.add_space(7.0);
                            }
                            render_show_more_footer(ui, hidden_count, &mut self.render_limit);
                            return;
                        }

                        // ViewFilter::All or ViewFilter::Todo
                        for cat in Category::ALL {
                            let cat_games: Vec<&Game> = filtered
                                .iter()
                                .copied()
                                .filter(|g| {
                                    if g.category != cat {
                                        return false;
                                    }
                                    // Avoid duplicating priority games already rendered in Priority Queue above
                                    if g.priority && g.status == Status::Todo {
                                        return false;
                                    }
                                    if self.separate_played_section && g.status != Status::Todo {
                                        return false;
                                    }
                                    true
                                })
                                .collect();

                            if !cat_games.is_empty() {
                                if budget == 0 {
                                    hidden_count += cat_games.len();
                                    continue;
                                }
                                render_section_header(
                                    ui,
                                    cat.title(),
                                    "",
                                    cat_games.len(),
                                    category_color(cat),
                                );
                                let take = cat_games.len().min(budget);
                                budget -= take;
                                hidden_count += cat_games.len() - take;
                                for g in &cat_games[..take] {
                                    render_game_card(
                                        ui,
                                        g,
                                        false,
                                        false,
                                        false,
                                        &mut pending_actions,
                                    );
                                    ui.add_space(7.0);
                                }
                                ui.add_space(12.0);
                            }
                        }

                        // Separate Played Vault & Dropped sections at bottom when enabled
                        if self.separate_played_section && self.view_filter == ViewFilter::All {
                            let played: Vec<&Game> = filtered
                                .iter()
                                .copied()
                                .filter(|g| g.status == Status::Played)
                                .collect();
                            if !played.is_empty() {
                                if budget == 0 {
                                    hidden_count += played.len();
                                } else {
                                    ui.separator();
                                    ui.add_space(10.0);
                                    render_section_header(
                                        ui,
                                        "PLAYED / COMPLETED VAULT",
                                        "Completed games automatically move here so your queue stays clean",
                                        played.len(),
                                        Color32::from_rgb(16, 185, 129),
                                    );
                                    let take = played.len().min(budget);
                                    budget -= take;
                                    hidden_count += played.len() - take;
                                    for g in &played[..take] {
                                        render_game_card(
                                            ui,
                                            g,
                                            false,
                                            false,
                                            false,
                                            &mut pending_actions,
                                        );
                                        ui.add_space(7.0);
                                    }
                                    ui.add_space(12.0);
                                }
                            }

                            let dropped: Vec<&Game> = filtered
                                .iter()
                                .copied()
                                .filter(|g| g.status == Status::Dropped)
                                .collect();
                            if !dropped.is_empty() {
                                if budget == 0 {
                                    hidden_count += dropped.len();
                                } else {
                                    ui.separator();
                                    ui.add_space(10.0);
                                    render_section_header(
                                        ui,
                                        "DROPPED / SKIPPED",
                                        "Click 'Restore' to move any game back to your To-Do list",
                                        dropped.len(),
                                        Color32::from_rgb(225, 29, 72),
                                    );
                                    let take = dropped.len().min(budget);
                                    hidden_count += dropped.len() - take;
                                    for g in &dropped[..take] {
                                        render_game_card(
                                            ui,
                                            g,
                                            false,
                                            false,
                                            false,
                                            &mut pending_actions,
                                        );
                                        ui.add_space(7.0);
                                    }
                                }
                            }
                        }

                        render_show_more_footer(ui, hidden_count, &mut self.render_limit);
                    });
            });

        let mut close_spinner = false;
        let mut respin = false;
        if let Some(sp) = self.spinner.as_mut() {
            let now = Instant::now();
            let dt = (now - sp.last_frame).as_secs_f32().clamp(0.001, 0.05);
            sp.last_frame = now;

            if sp.spinning {
                sp.wheel_pos += sp.wheel_vel * dt;
                // Friction slows down the drum smoothly; extra drag near the end for a crisp stop
                let drag = if sp.wheel_vel > 4.0 { 1.15 } else { 1.85 };
                sp.wheel_vel = (sp.wheel_vel - sp.wheel_vel * drag * dt - 0.35 * dt).max(0.0);
                if sp.wheel_vel <= 0.12 {
                    sp.wheel_vel = 0.0;
                    sp.wheel_pos = sp.wheel_pos.round();
                    sp.spinning = false;
                    sp.landed = true;
                }
                ctx.request_repaint();
            }

            if !sp.dragging_lever && sp.lever_pull > 0.0 {
                sp.lever_pull = (sp.lever_pull - dt * 4.5).max(0.0);
                ctx.request_repaint();
            }

            let pool_len = sp.pool.len();
            let center_slot = sp.wheel_pos.round() as isize;
            let wrap_idx = |slot: isize| -> usize {
                let m = ((slot % pool_len as isize) + pool_len as isize) as usize % pool_len;
                sp.pool[m]
            };
            let winner_game = self.games.get(wrap_idx(center_slot)).cloned();

            egui::Window::new("Random Game Picker")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .fixed_size(Vec2::new(660.0, 500.0))
                .frame(egui::Frame {
                    fill: Color32::from_rgb(16, 20, 29),
                    stroke: Stroke::new(
                        1.5_f32,
                        if sp.landed {
                            Color32::from_rgb(245, 185, 66)
                        } else {
                            Color32::from_rgb(56, 66, 86)
                        },
                    ),
                    rounding: Rounding::same(12.0),
                    inner_margin: Margin::same(16.0),
                    ..Default::default()
                })
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        let status_txt = if sp.spinning {
                            "SPINNING THE WHEEL..."
                        } else if sp.landed {
                            "WINNER SELECTED!"
                        } else {
                            "READY TO SPIN"
                        };
                        ui.label(
                            RichText::new(status_txt)
                                .size(13.5)
                                .strong()
                                .color(if sp.landed {
                                    Color32::from_rgb(245, 185, 66)
                                } else {
                                    Color32::from_rgb(167, 139, 250)
                                }),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("Close").clicked() {
                                close_spinner = true;
                            }
                            if !sp.spinning
                                && ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new("Spin!").strong().color(Color32::WHITE),
                                        )
                                        .fill(Color32::from_rgb(124, 58, 237)),
                                    )
                                    .clicked()
                            {
                                respin = true;
                            }
                        });
                    });

                    ui.add_space(10.0);

                    // 3D Curved Vertical Drum Wheel (full width)
                    let wheel_w = ui.available_width();
                    let wheel_h = 260.0;
                    let (wheel_rect, _) =
                        ui.allocate_exact_size(Vec2::new(wheel_w, wheel_h), Sense::hover());
                    let painter = ui.painter_at(wheel_rect);

                    // Arcade cabinet housing
                    painter.rect_filled(
                        wheel_rect,
                        Rounding::same(10.0),
                        Color32::from_rgb(10, 12, 18),
                    );
                    painter.rect_stroke(
                        wheel_rect,
                        Rounding::same(10.0),
                        Stroke::new(2.0_f32, Color32::from_rgb(45, 54, 72)),
                    );

                    let cy = wheel_rect.center().y;
                    let radius = wheel_h * 0.48;
                    let frac = sp.wheel_pos - sp.wheel_pos.floor();
                    let base_slot = sp.wheel_pos.floor() as isize;
                    let slot_angle_step = 0.42_f32; // radians per slot

                    // Draw curved drum panels (-4..=+4)
                    for offset in -4..=4 {
                        let rel = (offset as f32) - frac;
                        let a0 = (rel - 0.48) * slot_angle_step;
                        let a1 = (rel + 0.48) * slot_angle_step;
                        let am = (a0 + a1) * 0.5;
                        if am.abs() > 1.48 {
                            continue;
                        }

                        let y0 = cy + radius * a0.sin();
                        let y1 = cy + radius * a1.sin();
                        let top_y = y0.min(y1);
                        let bot_y = y0.max(y1);
                        if bot_y - top_y < 4.0 {
                            continue;
                        }

                        let cos_val = am.cos().clamp(0.15, 1.0);
                        let g_idx = wrap_idx(base_slot + offset);
                        let g = &self.games[g_idx];
                        let cat_col = category_color(g.category);

                        let is_center = offset == (frac.round() as isize);
                        let shade = 0.25 + 0.75 * cos_val;
                        let bg = if is_center && sp.landed {
                            Color32::from_rgb(56, 42, 16)
                        } else {
                            Color32::from_rgb(
                                (24.0 + (cat_col.r() as f32) * 0.18 * shade) as u8,
                                (28.0 + (cat_col.g() as f32) * 0.18 * shade) as u8,
                                (38.0 + (cat_col.b() as f32) * 0.18 * shade) as u8,
                            )
                        };

                        let panel_rect = Rect::from_min_max(
                            Pos2::new(wheel_rect.left() + 26.0, top_y),
                            Pos2::new(wheel_rect.right() - 26.0, bot_y),
                        );
                        painter.rect_filled(panel_rect, Rounding::same(4.0), bg);
                        painter.rect_stroke(
                            panel_rect,
                            Rounding::same(4.0),
                            Stroke::new(
                                if is_center && sp.landed { 2.0_f32 } else { 1.0_f32 },
                                if is_center && sp.landed {
                                    Color32::from_rgb(245, 185, 66)
                                } else {
                                    Color32::from_rgb(
                                        (60.0 * shade) as u8,
                                        (70.0 * shade) as u8,
                                        (90.0 * shade) as u8,
                                    )
                                },
                            ),
                        );

                        // Left category color stripe on each drum panel
                        let stripe = Rect::from_min_max(
                            panel_rect.min,
                            Pos2::new(panel_rect.left() + 6.0, panel_rect.bottom()),
                        );
                        painter.rect_filled(
                            stripe,
                            Rounding::same(2.0),
                            cat_col.linear_multiply(shade),
                        );

                        let font_sz = (15.5 * cos_val).clamp(9.0, 16.0);
                        let txt_col = Color32::from_rgba_unmultiplied(
                            245,
                            247,
                            252,
                            (255.0 * cos_val) as u8,
                        );
                        let max_chars = 56;
                        let label_txt = if g.title.chars().count() > max_chars {
                            let s: String = g.title.chars().take(max_chars - 1).collect();
                            format!("{s}...")
                        } else {
                            g.title.clone()
                        };
                        painter.text(
                            panel_rect.center(),
                            egui::Align2::CENTER_CENTER,
                            label_txt,
                            egui::FontId::proportional(font_sz),
                            txt_col,
                        );
                    }

                    // Center Pointer & Animated Clacker on Right Edge
                    let tick_bounce = if sp.spinning {
                        ((frac - 0.5).abs() * 2.0).clamp(0.0, 1.0)
                    } else {
                        1.0
                    };
                    let clack_y = cy - (1.0 - tick_bounce) * 7.0;
                    let ptr_left = wheel_rect.right() - 26.0;
                    let ptr_right = wheel_rect.right() - 4.0;
                    painter.add(egui::Shape::convex_polygon(
                        vec![
                            Pos2::new(ptr_left, cy),
                            Pos2::new(ptr_right, clack_y - 10.0),
                            Pos2::new(ptr_right, clack_y + 10.0),
                        ],
                        Color32::from_rgb(239, 68, 68),
                        Stroke::new(1.5_f32, Color32::from_rgb(254, 202, 202)),
                    ));
                    // Left pointer
                    painter.add(egui::Shape::convex_polygon(
                        vec![
                            Pos2::new(wheel_rect.left() + 26.0, cy),
                            Pos2::new(wheel_rect.left() + 4.0, cy - 9.0),
                            Pos2::new(wheel_rect.left() + 4.0, cy + 9.0),
                        ],
                        Color32::from_rgb(245, 185, 66),
                        Stroke::NONE,
                    ));

                    ui.add_space(12.0);

                    // Bottom: Winner Specs & Info Card
                    if sp.landed {
                        if let Some(g) = winner_game {
                            egui::Frame {
                                fill: Color32::from_rgb(22, 27, 38),
                                stroke: Stroke::new(1.0_f32, Color32::from_rgb(65, 76, 98)),
                                rounding: Rounding::same(8.0),
                                inner_margin: Margin::same(12.0),
                                ..Default::default()
                            }
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        RichText::new(&g.title)
                                            .size(16.0)
                                            .strong()
                                            .color(Color32::WHITE),
                                    );
                                    draw_pill(
                                        ui,
                                        g.category.short_label(),
                                        category_color(g.category).linear_multiply(0.26),
                                        category_color(g.category),
                                    );
                                    if !g.effort.is_empty() {
                                        let eff_col = match g.effort.as_str() {
                                            "high" => Color32::from_rgb(16, 185, 129),
                                            "medium" => Color32::from_rgb(245, 185, 66),
                                            _ => Color32::from_rgb(148, 163, 184),
                                        };
                                        draw_outline_pill(
                                            ui,
                                            &format!("{} effort", g.effort),
                                            eff_col,
                                        );
                                    }
                                    draw_outline_pill(
                                        ui,
                                        &g.platform,
                                        Color32::from_rgb(100, 116, 139),
                                    );
                                    if !g.release.is_empty() {
                                        draw_outline_pill(
                                            ui,
                                            &g.release,
                                            Color32::from_rgb(100, 116, 139),
                                        );
                                    }
                                });

                                ui.add_space(4.0);
                                ui.label(
                                    RichText::new(format!("Creator: {}", g.creator))
                                        .size(12.5)
                                        .strong()
                                        .color(Color32::from_rgb(203, 213, 225)),
                                );
                                if !g.youtubers.is_empty() {
                                    ui.label(
                                        RichText::new(format!(
                                            "Featured by: {}",
                                            g.youtubers.join(", ")
                                        ))
                                        .size(12.0)
                                        .color(Color32::from_rgb(148, 163, 184)),
                                    );
                                }
                                ui.add_space(4.0);
                                ui.label(
                                    RichText::new(&g.hook)
                                        .size(12.5)
                                        .color(Color32::from_rgb(226, 232, 240)),
                                );

                                ui.add_space(8.0);
                                ui.horizontal_wrapped(|ui| {
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                RichText::new("Open Page")
                                                    .strong()
                                                    .color(Color32::WHITE),
                                            )
                                            .fill(Color32::from_rgb(37, 99, 235)),
                                        )
                                        .clicked()
                                    {
                                        pending_actions.push(CardAction::OpenUrl(g.lookup_url()));
                                    }
                                    if ui.button("GJ").clicked() {
                                        pending_actions
                                            .push(CardAction::OpenUrl(g.search_url_for("gj")));
                                    }
                                    if ui.button("YT").clicked() {
                                        pending_actions.push(CardAction::OpenUrl(
                                            g.search_url_for("youtube"),
                                        ));
                                    }
                                    if g.status != Status::Played
                                        && ui.button("Mark Played").clicked()
                                    {
                                        pending_actions.push(CardAction::SetStatus(
                                            g.id.clone(),
                                            Status::Played,
                                        ));
                                    }
                                    if g.status != Status::Dropped && ui.button("Drop").clicked() {
                                        pending_actions.push(CardAction::SetStatus(
                                            g.id.clone(),
                                            Status::Dropped,
                                        ));
                                    }
                                    if !g.priority && ui.button("Pin Priority").clicked() {
                                        pending_actions
                                            .push(CardAction::TogglePriority(g.id.clone()));
                                    }
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                RichText::new("Reshuffle")
                                                    .strong()
                                                    .color(Color32::WHITE),
                                            )
                                            .fill(Color32::from_rgb(124, 58, 237)),
                                        )
                                        .clicked()
                                    {
                                        respin = true;
                                    }
                                });
                            });
                        }
                    } else {
                        ui.label(
                            RichText::new(format!(
                                "{} games loaded in wheel. Drag the red T-handle down and release to spin!",
                                pool_len
                            ))
                            .size(12.5)
                            .color(Color32::from_rgb(148, 163, 184)),
                        );
                    }
                });
        }
        if close_spinner {
            self.spinner = None;
        } else if respin {
            self.start_spinner();
        }

        self.apply_actions(pending_actions);
    }
}

fn configure_theme(ctx: &egui::Context) {
    let mut style = (*ctx.style()).clone();
    style.visuals = egui::Visuals::dark();
    style.visuals.window_fill = Color32::from_rgb(13, 15, 20);
    style.visuals.panel_fill = Color32::from_rgb(13, 15, 20);
    style.visuals.widgets.noninteractive.bg_fill = Color32::from_rgb(22, 26, 35);
    style.visuals.widgets.inactive.bg_fill = Color32::from_rgb(30, 35, 48);
    style.visuals.widgets.hovered.bg_fill = Color32::from_rgb(44, 52, 70);
    style.visuals.widgets.active.bg_fill = Color32::from_rgb(58, 68, 90);
    ctx.set_style(style);
}

fn category_color(cat: Category) -> Color32 {
    match cat {
        Category::Favorites => Color32::from_rgb(245, 158, 11),
        Category::Rewritten => Color32::from_rgb(167, 139, 250),
        Category::Gritty => Color32::from_rgb(239, 68, 68),
        Category::Subversive => Color32::from_rgb(59, 130, 246),
        Category::Freeroam => Color32::from_rgb(236, 72, 153),
        Category::Demos => Color32::from_rgb(6, 182, 212),
        Category::SoonToRelease => Color32::from_rgb(16, 185, 129),
    }
}

fn paint_legend_dot(ui: &mut egui::Ui, color: Color32, label: &str) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 5.0;
        let (rect, _) = ui.allocate_exact_size(Vec2::new(10.0, 14.0), Sense::hover());
        ui.painter().circle_filled(rect.center(), 4.5, color);
        ui.label(
            RichText::new(label)
                .size(12.0)
                .color(Color32::from_rgb(175, 184, 200)),
        );
    });
}

fn render_show_more_footer(ui: &mut egui::Ui, hidden_count: usize, render_limit: &mut usize) {
    if hidden_count == 0 {
        return;
    }
    ui.add_space(10.0);
    ui.horizontal(|ui| {
        if ui
            .add(
                egui::Button::new(
                    RichText::new(format!("Show 150 More ({hidden_count} more hidden)"))
                        .strong()
                        .color(Color32::WHITE),
                )
                .fill(Color32::from_rgb(37, 99, 235)),
            )
            .clicked()
        {
            *render_limit = render_limit.saturating_add(150);
        }
        if ui.button("Show All").clicked() {
            *render_limit = usize::MAX / 2;
        }
    });
    ui.add_space(16.0);
}

fn render_section_header(
    ui: &mut egui::Ui,
    title: &str,
    subtitle: &str,
    count: usize,
    accent: Color32,
) {
    ui.horizontal_wrapped(|ui| {
        let (dot_rect, _) = ui.allocate_exact_size(Vec2::new(10.0, 20.0), Sense::hover());
        ui.painter().rect_filled(
            Rect::from_center_size(dot_rect.center(), Vec2::new(4.0, 16.0)),
            Rounding::same(2.0),
            accent,
        );
        ui.label(
            RichText::new(title)
                .size(16.0)
                .strong()
                .color(Color32::from_rgb(240, 242, 248)),
        );
        let pill = egui::Frame {
            fill: accent.linear_multiply(0.22),
            stroke: Stroke::new(1.0_f32, accent.linear_multiply(0.6)),
            rounding: Rounding::same(10.0),
            inner_margin: Margin::symmetric(8.0, 1.5),
            ..Default::default()
        };
        pill.show(ui, |ui| {
            ui.label(
                RichText::new(count.to_string())
                    .size(12.0)
                    .strong()
                    .color(accent),
            );
        });
    });
    if !subtitle.is_empty() {
        ui.label(
            RichText::new(subtitle)
                .size(12.0)
                .color(Color32::from_rgb(142, 152, 170)),
        );
    }
    ui.add_space(6.0);
}

fn render_game_card(
    ui: &mut egui::Ui,
    game: &Game,
    in_priority_section: bool,
    can_move_up: bool,
    can_move_down: bool,
    actions: &mut Vec<CardAction>,
) {
    let is_played = game.status == Status::Played;
    let is_dropped = game.status == Status::Dropped;
    let is_priority = game.priority && game.status == Status::Todo;

    let (bg_fill, border_col, stripe_col) = if is_played {
        (
            Color32::from_rgb(16, 42, 29),
            Color32::from_rgb(34, 150, 98),
            Color32::from_rgb(16, 185, 129),
        )
    } else if is_dropped {
        (
            Color32::from_rgb(30, 20, 24),
            Color32::from_rgb(110, 45, 60),
            Color32::from_rgb(225, 29, 72),
        )
    } else if is_priority {
        (
            Color32::from_rgb(40, 32, 16),
            Color32::from_rgb(180, 130, 35),
            Color32::from_rgb(245, 185, 66),
        )
    } else {
        (
            Color32::from_rgb(22, 26, 35),
            Color32::from_rgb(46, 54, 70),
            category_color(game.category),
        )
    };

    let frame = egui::Frame {
        fill: bg_fill,
        stroke: Stroke::new(1.0_f32, border_col),
        rounding: Rounding::same(10.0),
        inner_margin: Margin {
            left: 16.0,
            right: 12.0,
            top: 10.0,
            bottom: 10.0,
        },
        ..Default::default()
    };

    let frame_resp =
        frame.show(ui, |ui| {
            let card_avail = ui.available_width();
            let wide_layout = card_avail >= 740.0;

            ui.horizontal_top(|ui| {
                // Left Tactile Painted Status Indicator (Click to toggle Played!)
                let (check_rect, check_resp) =
                    ui.allocate_exact_size(Vec2::new(28.0, 28.0), Sense::click());
                paint_status_circle(
                    ui.painter(),
                    check_rect.center(),
                    game.status,
                    check_resp.hovered(),
                );
                if check_resp
                    .on_hover_text(if is_played {
                        "Click to move back to To-Do"
                    } else {
                        "Click to mark as PLAYED"
                    })
                    .clicked()
                {
                    let next = if is_played || is_dropped {
                        Status::Todo
                    } else {
                        Status::Played
                    };
                    actions.push(CardAction::SetStatus(game.id.clone(), next));
                }

                ui.add_space(6.0);

                // Middle: Title, Status Pill, Metadata, Hook, YouTubers
                let info_w = if wide_layout {
                    (card_avail - 36.0 - 310.0).max(200.0)
                } else {
                    (card_avail - 40.0).max(120.0)
                };
                ui.vertical(|ui| {
                    ui.set_min_width(info_w);
                    ui.set_max_width(info_w);

                    ui.horizontal_wrapped(|ui| {
                        if is_played {
                            draw_pill(
                                ui,
                                "PLAYED",
                                Color32::from_rgb(16, 185, 129),
                                Color32::WHITE,
                            );
                        } else if is_dropped {
                            draw_pill(
                                ui,
                                "DROPPED",
                                Color32::from_rgb(159, 18, 57),
                                Color32::from_rgb(255, 228, 230),
                            );
                        } else if is_priority {
                            draw_pill(
                                ui,
                                &format!("#{} PRIORITY", game.priority_rank.max(1)),
                                Color32::from_rgb(245, 185, 66),
                                Color32::from_rgb(22, 16, 4),
                            );
                        } else if game.is_demo {
                            draw_pill(
                                ui,
                                "DEMO / ALPHA",
                                Color32::from_rgb(14, 116, 144),
                                Color32::from_rgb(207, 250, 254),
                            );
                        }

                        let title_text = if is_played || is_dropped {
                            RichText::new(&game.title)
                                .size(15.5)
                                .strong()
                                .strikethrough()
                                .color(Color32::from_rgb(148, 163, 184))
                        } else {
                            RichText::new(&game.title)
                                .size(15.5)
                                .strong()
                                .color(Color32::from_rgb(244, 246, 250))
                        };
                        ui.label(title_text);

                        draw_outline_pill(ui, &game.platform, stripe_col);
                    });

                    ui.label(
                        RichText::new(format!("By {}  |  {}", game.creator, game.release))
                            .size(12.0)
                            .color(Color32::from_rgb(155, 165, 184)),
                    );

                    ui.add_space(2.0);
                    ui.label(RichText::new(&game.hook).size(13.0).color(
                        if is_played || is_dropped {
                            Color32::from_rgb(148, 163, 184)
                        } else {
                            Color32::from_rgb(215, 222, 235)
                        },
                    ));

                    if !game.youtubers.is_empty() {
                        ui.add_space(3.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new("Covered by:")
                                    .size(12.0)
                                    .color(Color32::from_rgb(138, 148, 166)),
                            );
                            for yt in &game.youtubers {
                                draw_outline_pill(ui, yt, Color32::from_rgb(90, 102, 125));
                            }
                        });
                    }
                });

                if wide_layout {
                    // Right Action Column: Priority, Mark Played/Undo, Drop, Lookup Links
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                        ui.vertical(|ui| {
                            ui.horizontal(|ui| {
                                render_card_status_actions(
                                    ui,
                                    game,
                                    in_priority_section,
                                    can_move_up,
                                    can_move_down,
                                    is_played,
                                    is_dropped,
                                    actions,
                                );
                            });

                            ui.add_space(4.0);

                            ui.horizontal(|ui| {
                                render_card_link_actions(ui, game, actions);
                            });
                        });
                    });
                }
            });

            if !wide_layout {
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    render_card_status_actions(
                        ui,
                        game,
                        in_priority_section,
                        can_move_up,
                        can_move_down,
                        is_played,
                        is_dropped,
                        actions,
                    );
                    ui.separator();
                    render_card_link_actions(ui, game, actions);
                });
            }
        });

    // Paint thick colored accent stripe on left edge of card
    let r = frame_resp.response.rect;
    let stripe_rect = Rect::from_min_max(r.left_top(), Pos2::new(r.left() + 5.5, r.bottom()));
    ui.painter().rect_filled(
        stripe_rect,
        Rounding {
            nw: 10.0,
            sw: 10.0,
            ne: 0.0,
            se: 0.0,
        },
        stripe_col,
    );
}

#[allow(clippy::too_many_arguments)]
fn render_card_status_actions(
    ui: &mut egui::Ui,
    game: &Game,
    in_priority_section: bool,
    can_move_up: bool,
    can_move_down: bool,
    is_played: bool,
    is_dropped: bool,
    actions: &mut Vec<CardAction>,
) {
    // Priority reorder arrows when in priority section
    if in_priority_section {
        if ui
            .add_enabled(can_move_up, egui::Button::new("Up"))
            .on_hover_text("Move higher in Priority Queue")
            .clicked()
        {
            actions.push(CardAction::MovePriority(game.id.clone(), -1));
        }
        if ui
            .add_enabled(can_move_down, egui::Button::new("Dn"))
            .on_hover_text("Move lower in Priority Queue")
            .clicked()
        {
            actions.push(CardAction::MovePriority(game.id.clone(), 1));
        }
    }

    // Priority Star Button
    let (star_rect, star_resp) = ui.allocate_exact_size(Vec2::new(26.0, 24.0), Sense::click());
    let star_bg = if game.priority {
        Color32::from_rgb(72, 54, 18)
    } else if star_resp.hovered() {
        Color32::from_rgb(44, 50, 64)
    } else {
        Color32::from_rgb(30, 35, 46)
    };
    ui.painter()
        .rect_filled(star_rect, Rounding::same(6.0), star_bg);
    paint_star(
        ui.painter(),
        star_rect.center(),
        8.0,
        if game.priority {
            Color32::from_rgb(245, 185, 66)
        } else {
            Color32::from_rgb(115, 126, 148)
        },
        game.priority,
    );
    if star_resp
        .on_hover_text(if game.priority {
            "Remove from Priority Queue"
        } else {
            "Pin to Priority Queue"
        })
        .clicked()
    {
        actions.push(CardAction::TogglePriority(game.id.clone()));
    }

    // Primary Status Action Button
    if is_played {
        if ui
            .add(
                egui::Button::new(RichText::new("Move to To-Do").size(12.5).strong())
                    .fill(Color32::from_rgb(30, 41, 59)),
            )
            .clicked()
        {
            actions.push(CardAction::SetStatus(game.id.clone(), Status::Todo));
        }
    } else if is_dropped {
        if ui
            .add(
                egui::Button::new(RichText::new("Restore").size(12.5).strong())
                    .fill(Color32::from_rgb(30, 41, 59)),
            )
            .clicked()
        {
            actions.push(CardAction::SetStatus(game.id.clone(), Status::Todo));
        }
        if ui
            .add(
                egui::Button::new(
                    RichText::new("Mark Played")
                        .size(12.5)
                        .strong()
                        .color(Color32::WHITE),
                )
                .fill(Color32::from_rgb(16, 145, 100)),
            )
            .clicked()
        {
            actions.push(CardAction::SetStatus(game.id.clone(), Status::Played));
        }
    } else {
        if ui.button("Drop").clicked() {
            actions.push(CardAction::SetStatus(game.id.clone(), Status::Dropped));
        }
        if ui
            .add(
                egui::Button::new(
                    RichText::new("Mark Played")
                        .size(12.5)
                        .strong()
                        .color(Color32::WHITE),
                )
                .fill(Color32::from_rgb(16, 145, 100)),
            )
            .clicked()
        {
            actions.push(CardAction::SetStatus(game.id.clone(), Status::Played));
        }
    }

    if game.id.starts_with("custom-")
        && ui
            .button("Del")
            .on_hover_text("Delete custom game")
            .clicked()
    {
        actions.push(CardAction::DeleteCustom(game.id.clone()));
    }
}

fn render_card_link_actions(ui: &mut egui::Ui, game: &Game, actions: &mut Vec<CardAction>) {
    let primary_label = if game.direct_url.is_some() {
        "Open Page ->"
    } else if game.platform.contains("Steam") {
        "Find on Steam ->"
    } else if game.platform.contains("itch.io") && !game.platform.contains("Game Jolt") {
        "Find on itch.io ->"
    } else {
        "Find on Game Jolt ->"
    };

    if ui
        .add(
            egui::Button::new(
                RichText::new(primary_label)
                    .size(12.0)
                    .strong()
                    .color(Color32::from_rgb(191, 219, 254)),
            )
            .fill(Color32::from_rgb(30, 50, 82))
            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(59, 130, 246))),
        )
        .on_hover_text(game.lookup_url())
        .clicked()
    {
        actions.push(CardAction::OpenUrl(game.lookup_url()));
    }

    if ui
        .add(egui::Button::new(RichText::new("GJ").size(12.0)))
        .on_hover_text("Search on Game Jolt")
        .clicked()
    {
        actions.push(CardAction::OpenUrl(game.search_url_for("gj")));
    }
    if ui
        .add(egui::Button::new(RichText::new("itch").size(12.0)))
        .on_hover_text("Search on itch.io")
        .clicked()
    {
        actions.push(CardAction::OpenUrl(game.search_url_for("itch")));
    }
    if ui
        .add(egui::Button::new(RichText::new("YT").size(12.0)))
        .on_hover_text("Search playthroughs on YouTube")
        .clicked()
    {
        actions.push(CardAction::OpenUrl(game.search_url_for("youtube")));
    }
}

fn draw_pill(ui: &mut egui::Ui, text: &str, fill: Color32, text_color: Color32) {
    egui::Frame {
        fill,
        rounding: Rounding::same(6.0),
        inner_margin: Margin::symmetric(7.0, 2.0),
        ..Default::default()
    }
    .show(ui, |ui| {
        ui.add(
            egui::Label::new(RichText::new(text).size(12.0).strong().color(text_color))
                .wrap_mode(egui::TextWrapMode::Extend),
        );
    });
}

fn draw_outline_pill(ui: &mut egui::Ui, text: &str, border_color: Color32) {
    egui::Frame {
        fill: border_color.linear_multiply(0.14),
        stroke: Stroke::new(1.0_f32, border_color.linear_multiply(0.55)),
        rounding: Rounding::same(6.0),
        inner_margin: Margin::symmetric(7.0, 1.5),
        ..Default::default()
    }
    .show(ui, |ui| {
        ui.add(
            egui::Label::new(
                RichText::new(text)
                    .size(12.0)
                    .color(Color32::from_rgb(218, 224, 236)),
            )
            .wrap_mode(egui::TextWrapMode::Extend),
        );
    });
}

fn paint_status_circle(painter: &egui::Painter, center: Pos2, status: Status, hovered: bool) {
    let radius = 11.5;
    match status {
        Status::Played => {
            painter.circle_filled(center, radius, Color32::from_rgb(16, 185, 129));
            let p1 = Pos2::new(center.x - 5.0, center.y + 0.5);
            let p2 = Pos2::new(center.x - 1.2, center.y + 4.3);
            let p3 = Pos2::new(center.x + 5.5, center.y - 3.8);
            painter.line_segment([p1, p2], Stroke::new(2.5_f32, Color32::WHITE));
            painter.line_segment([p2, p3], Stroke::new(2.5_f32, Color32::WHITE));
        }
        Status::Dropped => {
            painter.circle_filled(
                center,
                radius,
                Color32::from_rgba_unmultiplied(225, 29, 72, 45),
            );
            painter.circle_stroke(
                center,
                radius,
                Stroke::new(1.8_f32, Color32::from_rgb(225, 29, 72)),
            );
            let d = 4.5;
            painter.line_segment(
                [
                    Pos2::new(center.x - d, center.y - d),
                    Pos2::new(center.x + d, center.y + d),
                ],
                Stroke::new(2.0_f32, Color32::from_rgb(251, 113, 133)),
            );
            painter.line_segment(
                [
                    Pos2::new(center.x + d, center.y - d),
                    Pos2::new(center.x - d, center.y + d),
                ],
                Stroke::new(2.0_f32, Color32::from_rgb(251, 113, 133)),
            );
        }
        Status::Todo => {
            let fill = if hovered {
                Color32::from_rgba_unmultiplied(16, 185, 129, 38)
            } else {
                Color32::from_rgb(20, 24, 32)
            };
            let stroke = if hovered {
                Color32::from_rgb(16, 185, 129)
            } else {
                Color32::from_rgb(110, 122, 144)
            };
            painter.circle_filled(center, radius, fill);
            painter.circle_stroke(center, radius, Stroke::new(2.0_f32, stroke));
            if hovered {
                let p1 = Pos2::new(center.x - 4.5, center.y + 0.5);
                let p2 = Pos2::new(center.x - 1.0, center.y + 3.8);
                let p3 = Pos2::new(center.x + 4.8, center.y - 3.2);
                painter.line_segment(
                    [p1, p2],
                    Stroke::new(2.0_f32, Color32::from_rgb(52, 211, 153)),
                );
                painter.line_segment(
                    [p2, p3],
                    Stroke::new(2.0_f32, Color32::from_rgb(52, 211, 153)),
                );
            }
        }
    }
}

fn paint_star(painter: &egui::Painter, center: Pos2, outer_r: f32, color: Color32, filled: bool) {
    let inner_r = outer_r * 0.44;
    let mut pts = [Pos2::ZERO; 10];
    for (i, pt) in pts.iter_mut().enumerate() {
        let angle = -std::f32::consts::FRAC_PI_2 + (i as f32) * (std::f32::consts::PI / 5.0);
        let r = if i % 2 == 0 { outer_r } else { inner_r };
        *pt = Pos2::new(center.x + r * angle.cos(), center.y + r * angle.sin());
    }
    if filled {
        for i in 0..5 {
            let tip = pts[i * 2];
            let v_right = pts[(i * 2 + 1) % 10];
            let v_left = pts[(i * 2 + 9) % 10];
            painter.add(egui::Shape::convex_polygon(
                vec![center, v_left, tip, v_right],
                color,
                Stroke::NONE,
            ));
        }
    } else {
        let mut outline = pts.to_vec();
        outline.push(pts[0]);
        painter.add(egui::Shape::line(outline, Stroke::new(1.5_f32, color)));
    }
}

fn state_file_path() -> PathBuf {
    if let Ok(mut exe) = std::env::current_exe() {
        exe.pop();
        exe.push("fnaf_backlog_state.json");
        return exe;
    }
    PathBuf::from("fnaf_backlog_state.json")
}

fn load_state() -> Option<PersistedState> {
    let path = state_file_path();
    let raw = std::fs::read_to_string(&path).ok()?;
    serde_json::from_str(&raw).ok()
}

#[cfg(windows)]
fn open_url(url: &str) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let _ = std::process::Command::new("rundll32")
        .args(["url.dll,FileProtocolHandler", url])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
}

#[cfg(not(windows))]
fn open_url(url: &str) {
    let _ = std::process::Command::new("xdg-open").arg(url).spawn();
}

const REMOTE_CATALOG_URL: &str =
    "https://raw.githubusercontent.com/0-cole/fnaf-backlog-tracker/main/games.json";

fn fetch_remote_catalog() -> Option<Vec<Game>> {
    let mut cmd = std::process::Command::new("curl");
    cmd.args(["-fsSL", "--max-time", "8", REMOTE_CATALOG_URL]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice::<Vec<Game>>(&out.stdout).ok()
}

fn main() -> eframe::Result<()> {
    if std::env::args().any(|a| a == "--export-games") {
        if let Ok(json) = serde_json::to_string_pretty(&default_games()) {
            let _ = std::fs::write("games.json", json);
        }
        return Ok(());
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1160.0, 820.0])
            .with_min_inner_size([360.0, 400.0])
            .with_title("FNAF Fangame Priority & Backlog Tracker"),
        ..Default::default()
    };

    eframe::run_native(
        "FNAF Fangame Priority & Backlog Tracker",
        options,
        Box::new(|cc| Ok(Box::new(BacklogApp::new(cc)))),
    )
}

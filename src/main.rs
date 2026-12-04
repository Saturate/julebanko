use std::{collections::BTreeMap, path::PathBuf, sync::Arc, time::Duration};

use askama::Template;
use axum::{
    Router,
    extract::State,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Redirect, Response},
    routing::get,
};
use chrono::{DateTime, Datelike, Timelike, Utc, Weekday};
use chrono_tz::Europe::Copenhagen;
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;

const LEVELS: [&str; 3] = ["1 række", "2 rækker", "Hele pladen"];
const MAX_EVENTS: usize = 200;
const HTMX: &str = include_str!("../static/htmx.min.js");
const OFFICE_HOURS: std::ops::Range<u32> = 7..18;

type Plate = Vec<Vec<u8>>;

#[derive(Deserialize)]
struct Config {
    site: String,
    players: Vec<Player>,
}

#[derive(Deserialize)]
struct Player {
    name: String,
    ntfy: Option<String>,
    #[serde(default)]
    auto_claim: bool,
    #[serde(default)]
    claimed: Vec<String>,
    plates: BTreeMap<String, Plate>,
}

#[derive(Serialize, Deserialize, Default)]
struct Store {
    #[serde(default)]
    drawn: Vec<u8>,
    #[serde(default)]
    latest: Vec<u8>,
    #[serde(default)]
    seen: BTreeMap<String, Vec<u8>>,
    #[serde(default)]
    claimed: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    fetch_error: bool,
    #[serde(default)]
    last_check: Option<DateTime<Utc>>,
    #[serde(default)]
    events: Vec<Event>,
    #[serde(skip)]
    failing_claims: Vec<(String, String)>,
}

#[derive(Serialize, Deserialize, Clone)]
struct Event {
    at: DateTime<Utc>,
    text: String,
}

struct App {
    cfg: Config,
    store: RwLock<Store>,
    http: reqwest::Client,
    state_path: PathBuf,
    dry_run: bool,
}

fn parse_drawn(html: &str) -> Vec<u8> {
    let mut out: Vec<u8> = html
        .split(r#"<div class="ball">"#)
        .skip(1)
        .filter_map(|s| {
            s.trim_start()
                .split(|c: char| !c.is_ascii_digit())
                .next()?
                .parse()
                .ok()
        })
        .filter(|n| (1..=90).contains(n))
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

fn full_rows(plates: &BTreeMap<String, Plate>, drawn: &[u8]) -> usize {
    plates
        .values()
        .map(|rows| {
            rows.iter()
                .filter(|r| r.iter().all(|n| drawn.contains(n)))
                .count()
        })
        .max()
        .unwrap_or(0)
}

fn closest_rows(plates: &BTreeMap<String, Plate>, drawn: &[u8]) -> Vec<(String, Vec<u8>)> {
    let mut rows: Vec<(String, Vec<u8>)> = plates
        .iter()
        .flat_map(|(name, rows)| {
            rows.iter().enumerate().filter_map(move |(i, row)| {
                let missing: Vec<u8> = row.iter().copied().filter(|n| !drawn.contains(n)).collect();
                (!missing.is_empty()).then(|| (format!("{name} række {}", i + 1), missing))
            })
        })
        .collect();
    rows.sort_by_key(|(label, missing)| (missing.len(), label.clone()));
    rows
}

fn join(nums: &[u8]) -> String {
    nums.iter()
        .map(u8::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

fn in_office_hours(now: DateTime<Utc>) -> bool {
    let local = now.with_timezone(&Copenhagen);
    !matches!(local.weekday(), Weekday::Sat | Weekday::Sun) && OFFICE_HOURS.contains(&local.hour())
}

fn local_time(t: DateTime<Utc>) -> String {
    t.with_timezone(&Copenhagen)
        .format("%d/%m %H:%M")
        .to_string()
}

impl App {
    fn log(store: &mut Store, text: String) {
        println!(
            "{} {text}",
            Utc::now()
                .with_timezone(&Copenhagen)
                .format("%Y-%m-%d %H:%M:%S")
        );
        store.events.push(Event {
            at: Utc::now(),
            text,
        });
        let overflow = store.events.len().saturating_sub(MAX_EVENTS);
        store.events.drain(..overflow);
    }

    async fn save(&self, store: &Store) {
        if self.dry_run {
            return;
        }
        let tmp = self.state_path.with_extension("tmp");
        let result = async {
            let json = serde_json::to_vec_pretty(store).map_err(std::io::Error::other)?;
            tokio::fs::write(&tmp, json).await?;
            tokio::fs::rename(&tmp, &self.state_path).await
        }
        .await;
        if let Err(e) = result {
            eprintln!("ERROR saving state to {}: {e}", self.state_path.display());
        }
    }

    async fn ntfy(&self, topic: Option<&str>, title: &str, body: String, priority: u8, tags: &str) {
        let Some(url) = topic else { return };
        let title = if self.dry_run {
            format!("TEST {title}")
        } else {
            title.to_owned()
        };
        let Ok(title) = HeaderValue::from_bytes(title.as_bytes()) else {
            return;
        };
        let sent = self
            .http
            .post(url)
            .header("Title", title)
            .header("Priority", priority.to_string())
            .header("Tags", tags)
            .header("Click", self.cfg.site.as_str())
            .body(body)
            .send()
            .await;
        match sent {
            Ok(r) if r.status().is_success() => {}
            Ok(r) => eprintln!("ERROR ntfy returned {}", r.status()),
            Err(e) => eprintln!("ERROR ntfy failed: {e}"),
        }
    }

    async fn claim(&self, player: &Player, level: &str) -> Result<bool, String> {
        let resp = self
            .http
            .post(format!(
                "{}/Home/Comment",
                self.cfg.site.trim_end_matches('/')
            ))
            .form(&[("author", player.name.as_str()), ("body", level)])
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status()));
        }
        let page = resp.text().await.map_err(|e| e.to_string())?;
        Ok(page.contains(&player.name))
    }

    async fn fetch_drawn(&self) -> Result<Vec<u8>, String> {
        let resp = self
            .http
            .get(&self.cfg.site)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status()));
        }
        let html = resp.text().await.map_err(|e| e.to_string())?;
        let drawn = parse_drawn(&html);
        if drawn.is_empty() {
            return Err("no numbers found on page; layout changed?".into());
        }
        Ok(drawn)
    }

    async fn check(&self) {
        let fetched = self.fetch_drawn().await;
        let mut store = self.store.write().await;
        store.last_check = Some(Utc::now());

        let drawn = match fetched {
            Ok(d) => d,
            Err(e) => {
                if !store.fetch_error {
                    store.fetch_error = true;
                    Self::log(&mut store, format!("Siden svarer ikke: {e}"));
                    for p in &self.cfg.players {
                        self.ntfy(
                            p.ntfy.as_deref(),
                            "Banko: siden svarer ikke",
                            e.clone(),
                            4,
                            "warning",
                        )
                        .await;
                    }
                    self.save(&store).await;
                } else {
                    eprintln!("ERROR fetch failed: {e}");
                }
                return;
            }
        };

        if store.fetch_error {
            store.fetch_error = false;
            Self::log(&mut store, "Siden svarer igen".into());
            for p in &self.cfg.players {
                self.ntfy(
                    p.ntfy.as_deref(),
                    "Banko: siden svarer igen",
                    "Tjekket kører igen.".into(),
                    2,
                    "white_check_mark",
                )
                .await;
            }
        }

        let new: Vec<u8> = drawn
            .iter()
            .copied()
            .filter(|n| !store.drawn.contains(n))
            .collect();
        if store.drawn.is_empty() {
            Self::log(
                &mut store,
                format!("Startede med {} trukne tal", drawn.len()),
            );
        } else if !new.is_empty() {
            store.latest = new.clone();
            Self::log(&mut store, format!("Nye tal: {}", join(&new)));
        }
        store.drawn = drawn.clone();

        for player in &self.cfg.players {
            let seen = store.seen.get(&player.name).cloned().unwrap_or_default();
            let new_for_player: Vec<u8> = drawn
                .iter()
                .copied()
                .filter(|n| !seen.contains(n))
                .collect();
            if !new_for_player.is_empty() {
                let close = closest_rows(&player.plates, &drawn);
                let near = close.first().is_some_and(|(_, m)| m.len() == 1);
                let lines: Vec<String> = close
                    .iter()
                    .take(3)
                    .map(|(l, m)| format!("{l}: mangler {}", join(m)))
                    .collect();
                let body = format!(
                    "Alle ({}): {}\n\nTættest:\n{}",
                    drawn.len(),
                    join(&drawn),
                    lines.join("\n")
                );
                let mut title = format!("Nye tal: {}", join(&new_for_player));
                if near {
                    title.push_str(" (1 fra banko)");
                }
                let (prio, tags) = if near {
                    (4, "rotating_light")
                } else {
                    (3, "christmas_tree")
                };
                self.ntfy(player.ntfy.as_deref(), &title, body, prio, tags)
                    .await;
                store.seen.insert(player.name.clone(), drawn.clone());
            }

            let best = full_rows(&player.plates, &drawn);
            for label in LEVELS.iter().take(best) {
                let already = store
                    .claimed
                    .get(&player.name)
                    .is_some_and(|c| c.iter().any(|x| x == label));
                if already {
                    continue;
                }
                let msg = if self.dry_run {
                    format!("TEST: ville registrere '{label}' for {}", player.name)
                } else if !player.auto_claim {
                    format!(
                        "BANKO for {}: {label}. Registrer selv på siden.",
                        player.name
                    )
                } else {
                    match self.claim(player, label).await {
                        Ok(true) => format!("BANKO registreret for {}: {label}", player.name),
                        Ok(false) => format!(
                            "BANKO sendt for {}: {label}, men navnet ses ikke på siden. Tjek selv.",
                            player.name
                        ),
                        Err(e) => {
                            let key = (player.name.clone(), (*label).to_owned());
                            if store.failing_claims.contains(&key) {
                                eprintln!(
                                    "ERROR claim retry for {} '{label}' failed: {e}",
                                    player.name
                                );
                            } else {
                                store.failing_claims.push(key);
                                let msg = format!(
                                    "BANKO for {}: {label}, men registrering fejlede ({e}). Prøver igen.",
                                    player.name
                                );
                                Self::log(&mut store, msg.clone());
                                self.ntfy(
                                    player.ntfy.as_deref(),
                                    "BANKO, men registrering fejlede",
                                    msg,
                                    5,
                                    "warning",
                                )
                                .await;
                            }
                            continue;
                        }
                    }
                };
                store
                    .failing_claims
                    .retain(|(n, l)| !(n == &player.name && l == label));
                if !self.dry_run {
                    store
                        .claimed
                        .entry(player.name.clone())
                        .or_default()
                        .push((*label).to_owned());
                }
                Self::log(&mut store, msg.clone());
                self.ntfy(
                    player.ntfy.as_deref(),
                    &format!("BANKO: {label}"),
                    format!("{msg}\nHusk pladen når du henter gaven."),
                    5,
                    "tada",
                )
                .await;
            }
        }

        self.save(&store).await;
    }
}

struct Cell {
    n: u8,
    hit: bool,
    fresh: bool,
}

struct RowView {
    cells: Vec<Cell>,
    done: bool,
}

struct PlateView {
    name: String,
    rows: Vec<RowView>,
    done_rows: usize,
}

struct RowHint {
    label: String,
    missing: String,
    count: usize,
}

struct PlayerView {
    name: String,
    auto_claim: bool,
    claimed: Vec<String>,
    closest: Vec<RowHint>,
    plates: Vec<PlateView>,
}

struct BoardView {
    players: Vec<PlayerView>,
    numbers: Vec<Vec<Cell>>,
    count: usize,
    latest: String,
    last_check: String,
    site_down: bool,
    events: Vec<(String, String)>,
}

#[derive(Template)]
#[template(path = "index.html")]
struct IndexPage<'a> {
    b: &'a BoardView,
}

#[derive(Template)]
#[template(path = "board.html")]
struct BoardPartial<'a> {
    b: &'a BoardView,
}

async fn build_view(app: &App) -> BoardView {
    let store = app.store.read().await;
    let drawn = &store.drawn;
    let cell = |n: u8| Cell {
        n,
        hit: n != 0 && drawn.contains(&n),
        fresh: n != 0 && store.latest.contains(&n),
    };

    let players = app
        .cfg
        .players
        .iter()
        .map(|p| PlayerView {
            name: p.name.clone(),
            auto_claim: p.auto_claim,
            claimed: store.claimed.get(&p.name).cloned().unwrap_or_default(),
            closest: closest_rows(&p.plates, drawn)
                .into_iter()
                .take(3)
                .map(|(label, m)| RowHint {
                    label,
                    count: m.len(),
                    missing: join(&m),
                })
                .collect(),
            plates: p
                .plates
                .iter()
                .map(|(name, rows)| PlateView {
                    name: name.clone(),
                    done_rows: rows
                        .iter()
                        .filter(|r| r.iter().all(|n| drawn.contains(n)))
                        .count(),
                    rows: rows
                        .iter()
                        .map(|row| {
                            let mut cols = [0u8; 9];
                            for &n in row {
                                cols[usize::from(n / 10).min(8)] = n;
                            }
                            RowView {
                                cells: cols.into_iter().map(cell).collect(),
                                done: row.iter().all(|n| drawn.contains(n)),
                            }
                        })
                        .collect(),
                })
                .collect(),
        })
        .collect();

    BoardView {
        players,
        numbers: (0..9u8)
            .map(|r| (1..=10u8).map(|c| cell(r * 10 + c)).collect())
            .collect(),
        count: drawn.len(),
        latest: join(&store.latest),
        last_check: store
            .last_check
            .map(local_time)
            .unwrap_or_else(|| "aldrig".into()),
        site_down: store.fetch_error,
        events: store
            .events
            .iter()
            .rev()
            .take(30)
            .map(|e| (local_time(e.at), e.text.clone()))
            .collect(),
    }
}

fn render(t: Result<String, askama::Error>) -> Response {
    match t {
        Ok(html) => Html(html).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn index(State(app): State<Arc<App>>) -> Response {
    let view = build_view(&app).await;
    render(IndexPage { b: &view }.render())
}

async fn board(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    if !headers.contains_key("hx-request") {
        return Redirect::to("/").into_response();
    }
    let view = build_view(&app).await;
    render(BoardPartial { b: &view }.render())
}

async fn htmx() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/javascript"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        HTMX,
    )
}

async fn poller(app: Arc<App>, every: Duration) {
    let mut first = true;
    loop {
        if first || in_office_hours(Utc::now()) {
            app.check().await;
            first = false;
        }
        tokio::time::sleep(every).await;
    }
}

async fn shutdown() {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("SIGTERM handler");
    tokio::select! {
        _ = term.recv() => {},
        _ = tokio::signal::ctrl_c() => {},
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let env = |k: &str, d: &str| std::env::var(k).unwrap_or_else(|_| d.to_owned());
    let config_path = env("BANKO_CONFIG", "config.json");
    let state_path = PathBuf::from(env("BANKO_STATE", "state.json"));
    let poll_secs: u64 = env("BANKO_POLL_SECONDS", "300")
        .parse()
        .expect("BANKO_POLL_SECONDS must be a number");
    let listen = env("BANKO_LISTEN", "0.0.0.0:8080");
    let dry_run = env("BANKO_DRY_RUN", "") == "1";

    let cfg: Config =
        serde_json::from_str(&std::fs::read_to_string(&config_path).expect("read config"))
            .expect("parse config");
    let mut store: Store = std::fs::read_to_string(&state_path)
        .ok()
        .map(|s| serde_json::from_str(&s).expect("parse state"))
        .unwrap_or_default();
    for p in &cfg.players {
        let claimed = store.claimed.entry(p.name.clone()).or_default();
        for c in &p.claimed {
            if !claimed.contains(c) {
                claimed.push(c.clone());
            }
        }
    }

    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .user_agent("banko-watcher")
        .build()
        .expect("http client");

    let app = Arc::new(App {
        cfg,
        store: RwLock::new(store),
        http,
        state_path,
        dry_run,
    });
    println!(
        "banko: {} players, polling every {poll_secs}s, dry_run={dry_run}",
        app.cfg.players.len()
    );

    tokio::spawn(poller(app.clone(), Duration::from_secs(poll_secs)));

    let router = Router::new()
        .route("/", get(index))
        .route("/board", get(board))
        .route("/htmx.min.js", get(htmx))
        .route("/healthz", get(|| async { "ok" }))
        .with_state(app);

    let listener = tokio::net::TcpListener::bind(&listen).await.expect("bind");
    println!("listening on {listen}");
    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown())
        .await
        .expect("serve");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_balls_and_ignores_grid_labels() {
        let html = r#"<div class="ball">
            23
        </div><div class="ball-table-cell">10</div><div class="ball"> 5 </div><div class="ball">23</div>"#;
        assert_eq!(parse_drawn(html), vec![5, 23]);
    }

    #[test]
    fn two_full_rows_on_same_plate_count_as_two() {
        let plates = BTreeMap::from([(
            "D".to_owned(),
            vec![
                vec![9, 16, 36, 75, 87],
                vec![34, 48, 58, 62, 82],
                vec![6, 24, 49, 66, 88],
            ],
        )]);
        let drawn = [9, 16, 36, 75, 87, 34, 48, 58, 62, 82];
        assert_eq!(full_rows(&plates, &drawn), 2);
    }

    #[test]
    fn rows_on_different_plates_do_not_add_up() {
        let plates = BTreeMap::from([
            (
                "A".to_owned(),
                vec![
                    vec![1, 2, 3, 4, 5],
                    vec![11, 12, 13, 14, 15],
                    vec![21, 22, 23, 24, 25],
                ],
            ),
            (
                "B".to_owned(),
                vec![
                    vec![31, 32, 33, 34, 35],
                    vec![41, 42, 43, 44, 45],
                    vec![51, 52, 53, 54, 55],
                ],
            ),
        ]);
        let drawn = [1, 2, 3, 4, 5, 31, 32, 33, 34, 35];
        assert_eq!(full_rows(&plates, &drawn), 1);
    }
}

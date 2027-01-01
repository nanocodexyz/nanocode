pub const FAMILY: &str = "gatelog";
pub const VERSION: u8 = 2;
pub const BASE_VERSION: u8 = 1;

pub const SHARD_FAMILY: &str = "gatelog_shard";
pub const SHARD_VERSION: u8 = 2;

pub const LOG_FAMILY: &str = "gatelog_log";
pub const LOG_VERSION: u8 = 1;

pub const SNAPSHOT_FAMILY: &str = "gatelog_snapshot";
pub const SNAPSHOT_VERSION: u8 = 8;
pub const SECTIONED_SNAPSHOT: u8 = 7;
pub const CHUNKED_SNAPSHOT: u8 = 8;
pub const SNAPSHOT_READS: [u8; 1] = [SNAPSHOT_VERSION];
pub const SNAPSHOT_RELEASES: [(u8, Option<&str>); 1] = [(CHUNKED_SNAPSHOT, Some("build-1d16897"))];

pub const GATE_DELTA_FAMILY: &str = "gatelog_delta";
pub const GATE_DELTA_VERSION: u8 = 1;
pub const GATE_DELTA_WINDOW_VERSION: u8 = 2;
pub const DEFAULT_GATE_DELTA: Option<u8> = Some(GATE_DELTA_WINDOW_VERSION);

pub const CODEX_TURN_FAMILY: &str = "gatelog_codex_turn";
pub const CODEX_TURN_VERSION: u8 = 1;
pub const DEFAULT_CODEX_TURN: Option<u8> = Some(CODEX_TURN_VERSION);

pub const GATE_FRAME_FAMILY: &str = "gatelog_frame";
pub const GATE_FRAME_VERSION: u8 = 1;

pub const TEMPLATE_VERSION: u8 = 1;

pub const CELLS_FAMILY: &str = "gatelog_cells";
pub const CELLS_INLINE_VERSION: u8 = 1;
pub const CELLS_SLOT_VERSION: u8 = 2;
pub const CELLS_VERSION: u8 = 3;

const GATE_DELTA_RELEASES: &[(u8, Option<&str>)] = &[
    (GATE_DELTA_VERSION, Some("build-79b2d1e")),
    (GATE_DELTA_WINDOW_VERSION, None),
];
const CODEX_TURN_RELEASES: &[(u8, Option<&str>)] = &[(CODEX_TURN_VERSION, Some("build-79b2d1e"))];
const GATE_FRAME_RELEASES: &[(u8, Option<&str>)] = &[(GATE_FRAME_VERSION, None)];
const CELLS_RELEASES: &[(u8, Option<&str>)] = &[
    (CELLS_INLINE_VERSION, Some("build-5716e5d")),
    (CELLS_SLOT_VERSION, Some("build-37c503f")),
    (CELLS_VERSION, None),
];
const LOG_RELEASES: &[(u8, Option<&str>)] = &[(LOG_VERSION, Some("build-8afb98b"))];
const SHARD_RELEASES: &[(u8, Option<&str>)] = &[(SHARD_VERSION, Some("build-8afb98b"))];
const RELEASES: &[(u8, Option<&str>)] = &[
    (BASE_VERSION, Some("build-8afb98b")),
    (VERSION, Some("build-a648294")),
];

fn checked_releases(
    table: &[(u8, Option<&'static str>)],
    newest: u8,
    label: &str,
) -> Vec<(u8, Option<&'static str>)> {
    assert_eq!(
        table.last().map(|(format, _)| *format),
        Some(newest),
        "the newest {label} format is registered last"
    );
    table.to_vec()
}

#[must_use]
pub fn gate_delta_releases() -> Vec<(u8, Option<&'static str>)> {
    GATE_DELTA_RELEASES.to_vec()
}

#[must_use]
pub fn gate_delta_default() -> Option<u8> {
    DEFAULT_GATE_DELTA
}

#[must_use]
pub fn gate_deltas_written() -> bool {
    gate_delta_default().is_some() || crate::sim::gate_deltas_released()
}

#[must_use]
pub fn codex_turn_releases() -> Vec<(u8, Option<&'static str>)> {
    CODEX_TURN_RELEASES.to_vec()
}

#[must_use]
pub fn codex_turn_default() -> Option<u8> {
    DEFAULT_CODEX_TURN
}

#[must_use]
pub fn codex_turns_written() -> bool {
    codex_turn_default().is_some() || crate::sim::codex_turns_released()
}

#[must_use]
pub fn gate_frame_releases() -> Vec<(u8, Option<&'static str>)> {
    GATE_FRAME_RELEASES.to_vec()
}

#[must_use]
pub fn releases() -> Vec<(u8, Option<&'static str>)> {
    checked_releases(RELEASES, VERSION, "gate log")
}

#[must_use]
pub fn shard_releases() -> Vec<(u8, Option<&'static str>)> {
    checked_releases(SHARD_RELEASES, SHARD_VERSION, "gate shard")
}

#[must_use]
pub fn snapshot_releases() -> Vec<(u8, Option<&'static str>)> {
    checked_releases(
        &SNAPSHOT_RELEASES,
        SNAPSHOT_VERSION,
        "gate log fold snapshot",
    )
}

#[must_use]
pub fn snapshot_reads(version: u8) -> bool {
    SNAPSHOT_READS.contains(&version)
}

#[must_use]
pub fn cells_releases() -> Vec<(u8, Option<&'static str>)> {
    checked_releases(CELLS_RELEASES, CELLS_VERSION, "Code Mode cell journal")
}

#[must_use]
pub fn log_releases() -> Vec<(u8, Option<&'static str>)> {
    checked_releases(LOG_RELEASES, LOG_VERSION, "append-only gate log")
}

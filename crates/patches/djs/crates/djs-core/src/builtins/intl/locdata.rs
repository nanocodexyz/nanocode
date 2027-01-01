const DATA: &[u8] = include_bytes!("locdata.bin");

const fn slice(start: usize, end: usize) -> &'static str {
    let bytes = DATA.split_at(end).0.split_at(start).1;
    match core::str::from_utf8(bytes) {
        Ok(s) => s,
        Err(_) => panic!("invalid utf-8 in locdata.bin"),
    }
}

pub(super) const MIN_KEEP: &str = slice(0, 110);
pub(super) const LIKELY: &str = slice(110, 112253);
pub(super) const LANG_ALIAS: &str = slice(112253, 115984);
pub(super) const REGION_ALIAS: &str = slice(115984, 118499);
pub(super) const SCRIPT_ALIAS: &str = slice(118499, 118509);
pub(super) const VARIANT_ALIAS: &str = slice(118509, 118541);
pub(super) const EXT_ALIAS: &str = slice(118541, 124848);
pub(super) const REGION_HC: &str = slice(124848, 125584);
pub(super) const REGION_CA: &str = slice(125584, 127674);
pub(super) const REGION_WK: &str = slice(127674, 128911);
pub(super) const REGION_TZ: &str = slice(128911, 137056);
pub(super) const LOCALE_HC: &str = slice(137056, 137118);
pub(super) const LOCALE_CA: &str = slice(137118, 137118);
pub(super) const LOCALE_WK: &str = slice(137118, 137118);
pub(super) const LOCALE_NU: &str = slice(137118, 137666);
pub(super) const LOCALE_CO: &str = slice(137666, 138005);
pub(super) const RTL_SCRIPTS: &str = slice(138005, 138189);
pub(super) const SUPPORTED_CALENDAR: &str = slice(138189, 138351);
pub(super) const SUPPORTED_COLLATION: &str = slice(138351, 138431);
pub(super) const SUPPORTED_CURRENCY: &str = slice(138431, 139078);
pub(super) const SUPPORTED_NUMBERING_SYSTEM: &str = slice(139078, 139525);
pub(super) const SUPPORTED_TIME_ZONE: &str = slice(139525, 146350);
pub(super) const SUPPORTED_UNIT: &str = slice(146350, 146700);

use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub const BACKGROUND_ENV: &str = "ARDIA_BACKGROUND";
pub const DATA_DIR_ENV: &str = "ARDIA_DATA_DIR";
pub const REMOTE_DEBUGGING_PORT_ENV: &str = "ARDIA_REMOTE_DEBUGGING_PORT";
pub const INSTANCE_ENV: &str = "ARDIA_INSTANCE";
pub const SWITCHES_ENV: &str = "ARDIA_SWITCHES";
pub const MEMORY_TUNING_SWITCH: &str = "memoryTuning";

const DISABLED_FEATURES: &str = "MacAppCodeSignClone,DevToolsAcceptDebuggingConnections,AutofillAiWalletPrivatePasses,SettingsGlowupJourneys,AsyncLiveResize";
const ENABLED_FEATURES: &str = "WebContentsDiscard,BrowserInitiatedAutomaticPictureInPicture,MacOcclusionForceShutoff,\
ImprovedStartupBestEffortDelay:StartupDelayStopOnLoadingTimedOut/true,CPUMeasurementInFreezingPolicy:freezing_visible_protection_time/0s";
const TUNED_FEATURES: &str = "HoldCompositorWhileOccluded:hold_for/120s,ReclaimPrepaintTilesWhenIdle,ReclaimOldPrepaintTiles,EvictionUnlocksResources,BackForwardCacheSize:cache_size/1,BackForwardCacheTimeToLiveControl:time_to_live_seconds/180,KillSpareRenderOnMemoryPressure";
pub const UNFOCUSED_FULL_SCREEN_REFUSAL: &str = "SuppressFullscreenFromUnfocusedView";
const AUTO_ACCEPT_PREFIXES: &[&str] = &[
    "auto-accept-",
    "auto-grant-",
    "auto-select-",
    "use-fake-ui-",
];
const AUTO_ACCEPT_SWITCHES: &[&str] = &["allow-http-screen-capture"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchOptions {
    pub program: String,
    pub user_data_dir: PathBuf,
    pub scratch_data_dir: bool,
    pub background: bool,
    pub allow_occlusion: bool,
    pub allow_audio: bool,
    pub mock_keychain: bool,
    pub remote_debugging_port: Option<u16>,
    pub page_full_screen_without_key_window: bool,
    pub test_hooks: bool,
    pub memory_tuning: bool,
    pub extra_switches: Vec<String>,
    pub passthrough: Vec<String>,
}

pub fn instance_flag(instance: Option<&str>, key: &str) -> bool {
    let Some(list) = instance else {
        return false;
    };
    list.split(',')
        .map(str::trim)
        .filter_map(|entry| match entry.split_once('=') {
            Some((name, value)) if name.trim() == key => Some(value.trim()),
            None if entry == key => Some("1"),
            _ => None,
        })
        .next_back()
        .is_some_and(|value| !matches!(value, "" | "0" | "off" | "false"))
}

pub fn is_background() -> bool {
    std::env::var(BACKGROUND_ENV).is_ok_and(|value| value == "1")
}

pub fn switch_value(text: &str, name: &str) -> Option<bool> {
    text.split(',')
        .filter_map(|piece| {
            let (key, value) = piece.split_once('=')?;
            if !key.trim().eq_ignore_ascii_case(name) {
                return None;
            }
            match value.trim().to_ascii_lowercase().as_str() {
                "on" | "1" | "true" => Some(true),
                "off" | "0" | "false" => Some(false),
                _ => None,
            }
        })
        .next_back()
}

fn add_memory_tuning_args(args: &mut Vec<String>, tuning: bool) {
    if tuning {
        args.push(format!("--enable-features={TUNED_FEATURES}"));
        args.push("--force-gpu-mem-discardable-limit-mb=128".into());
    }
    args.push("--js-flags=--no-memory-reducer".into());
}

impl LaunchOptions {
    pub fn new(user_data_dir: impl Into<PathBuf>) -> Self {
        Self {
            program: "Ardia".into(),
            user_data_dir: user_data_dir.into(),
            scratch_data_dir: false,
            background: false,
            allow_occlusion: false,
            allow_audio: false,
            mock_keychain: false,
            remote_debugging_port: None,
            page_full_screen_without_key_window: false,
            test_hooks: false,
            memory_tuning: true,
            extra_switches: Vec::new(),
            passthrough: Vec::new(),
        }
    }

    pub fn from_environment(installed_data_dir: &Path) -> Self {
        let scratch = std::env::var_os(DATA_DIR_ENV)
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from);
        let mut options = Self::new(
            scratch
                .as_deref()
                .unwrap_or(installed_data_dir)
                .join("Chromium"),
        );
        options.scratch_data_dir = scratch.is_some();
        options.mock_keychain = scratch.is_some();
        options.background = is_background();
        options.remote_debugging_port = std::env::var(REMOTE_DEBUGGING_PORT_ENV)
            .ok()
            .and_then(|port| port.parse::<u16>().ok())
            .filter(|port| *port > 0);
        let mut args = std::env::args();
        if let Some(program) = args.next() {
            options.program = program;
        }
        options.passthrough = args.collect();
        options
    }

    pub fn to_args(&self) -> Vec<String> {
        let mut args = vec![
            format!("--user-data-dir={}", self.user_data_dir.display()),
            "--enable-smooth-scrolling".into(),
            "--disable-stack-profiler".into(),
            format!("--disable-features={DISABLED_FEATURES}"),
            format!("--enable-features={ENABLED_FEATURES}"),
            self.unfocused_full_screen_switch(),
            "--profile-directory=Default".into(),
        ];
        add_memory_tuning_args(&mut args, self.memory_tuning);
        if self.mock_keychain {
            args.push("--use-mock-keychain".into());
        }
        if self.background {
            if !self.allow_occlusion {
                args.push("--disable-backgrounding-occluded-windows".into());
            }
            if !self.allow_audio {
                args.push("--mute-audio".into());
            }
            args.push("--use-fake-device-for-media-stream".into());
            args.push("--disable-modal-animations".into());
            args.push("--ardia-background".into());
        }
        let (extra, extra_tail) = split_at_terminator(&self.extra_switches);
        let (forwarded, forwarded_tail) = split_at_terminator(&self.passthrough);
        let mut terminated = extra_tail.is_some();
        let mut positional = extra_tail.unwrap_or_default();
        let forwarded: Vec<String> = forwarded.iter().map(|arg| as_chromium_reads(arg)).collect();
        args.extend(
            extra
                .iter()
                .map(|arg| as_chromium_reads(arg))
                .filter(|switch| !self.refuses(switch)),
        );
        if self.mock_keychain
            && let Some(port) = self.remote_debugging_port
        {
            args.push(format!("--remote-debugging-port={port}"));
            args.push("--remote-allow-origins=*".into());
        }
        if self.mock_keychain {
            if let Some(tail) = forwarded_tail {
                terminated = true;
                positional.extend(tail);
            }
            let mut passthrough = forwarded.iter().peekable();
            while let Some(arg) = passthrough.next() {
                if is_cocoa_default(arg) && passthrough.peek().is_some() {
                    passthrough.next();
                    continue;
                }
                if self.refuses(arg) || arg.starts_with("--ardia-") || arg.starts_with("-psn_") {
                    continue;
                }
                args.push(arg.clone());
            }
        }
        if !self.allows_page_full_screen_without_key_window() {
            args = keep_feature_enabled(args, UNFOCUSED_FULL_SCREEN_REFUSAL);
        }
        args = drop_malformed_enables(args);
        let mut full = vec![self.program.clone()];
        full.extend(merge_feature_lists(&args));
        if terminated {
            full.push("--".into());
            full.extend(positional);
        }
        full
    }

    fn unfocused_full_screen_switch(&self) -> String {
        if self.allows_page_full_screen_without_key_window() {
            format!("--disable-features={UNFOCUSED_FULL_SCREEN_REFUSAL}")
        } else {
            format!("--enable-features={UNFOCUSED_FULL_SCREEN_REFUSAL}")
        }
    }

    pub fn allows_page_full_screen_without_key_window(&self) -> bool {
        self.page_full_screen_without_key_window
            && self.background
            && self.scratch_data_dir
            && self.mock_keychain
    }

    fn keeps_auto_accept(&self) -> bool {
        self.test_hooks && self.scratch_data_dir && self.mock_keychain && !self.background
    }

    fn refuses(&self, switch: &str) -> bool {
        let auto_accepts = !self.keeps_auto_accept() && is_auto_accept_switch(switch);
        let test_only = !self.mock_keychain
            && TEST_ONLY_SWITCHES
                .iter()
                .any(|refused| switch.starts_with(refused));
        let reserved = is_reserved_switch(switch);
        let seeds = !self.allows_page_full_screen_without_key_window() && is_seed_switch(switch);
        auto_accepts || test_only || reserved || seeds
    }
}

fn split_at_terminator(args: &[String]) -> (&[String], Option<Vec<String>>) {
    match args.iter().position(|arg| as_chromium_reads(arg) == "--") {
        Some(at) => (
            &args[..at],
            Some(
                args[at + 1..]
                    .iter()
                    .map(|arg| as_chromium_reads(arg))
                    .filter(|arg| !arg.is_empty() && !arg.starts_with('-'))
                    .collect(),
            ),
        ),
        None => (args, None),
    }
}

pub fn is_auto_accept_switch(arg: &str) -> bool {
    let arg = arg.trim_matches(chromium_whitespace);
    let Some(name) = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-')) else {
        return false;
    };
    let name = name
        .split_once('=')
        .map_or(name, |(name, _)| name)
        .to_ascii_lowercase();
    AUTO_ACCEPT_PREFIXES
        .iter()
        .any(|prefix| name.starts_with(prefix))
        || AUTO_ACCEPT_SWITCHES.contains(&name.as_str())
}

pub const RESERVED_SWITCHES: &[&str] = &["user-data-dir"];

pub fn is_reserved_switch(arg: &str) -> bool {
    let arg = arg.trim_matches(chromium_whitespace);
    let Some(name) = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-')) else {
        return false;
    };
    let name = name.split_once('=').map_or(name, |(name, _)| name);
    RESERVED_SWITCHES.contains(&name)
}

pub const SEED_SWITCHES: &[&str] = &[
    "--accept-empty-variations-seed-signature",
    "--variations-test-seed-path",
    "--variations-seed-path",
    "--enable-field-trial-config",
    "--force-fieldtrials",
    "--force-fieldtrial-params",
];

pub fn is_seed_switch(arg: &str) -> bool {
    let arg = arg.trim_matches(chromium_whitespace);
    let Some(name) = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-')) else {
        return false;
    };
    let name = name.split_once('=').map_or(name, |(name, _)| name);
    SEED_SWITCHES
        .iter()
        .any(|seed| seed.trim_start_matches('-') == name)
}

pub const TEST_ONLY_SWITCHES: &[&str] = &[
    "--use-mock-keychain",
    "--remote-debugging-port",
    "--remote-debugging-pipe",
    "--remote-allow-origins",
];

fn is_cocoa_default(arg: &str) -> bool {
    let mut chars = arg.chars();
    chars.next() == Some('-')
        && chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && !arg.starts_with("-psn_")
}

fn feature_name(entry: &str) -> &str {
    let entry = entry.trim_matches(chromium_whitespace);
    let entry = entry
        .strip_prefix('*')
        .unwrap_or(entry)
        .trim_start_matches(chromium_whitespace);
    let end = entry.find(['<', ':', '.']).unwrap_or(entry.len());
    entry[..end].trim_end_matches(chromium_whitespace)
}

fn chromium_whitespace(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ')
}

pub fn as_chromium_reads(arg: &str) -> String {
    arg.trim_matches(chromium_whitespace).to_owned()
}

fn disable_list(arg: &str) -> Option<&str> {
    let name = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-'))?;
    name.strip_prefix("disable-features=")
}

fn enable_list(arg: &str) -> Option<&str> {
    let name = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-'))?;
    name.strip_prefix("enable-features=")
}

pub fn keep_feature_enabled(args: Vec<String>, feature: &str) -> Vec<String> {
    args.into_iter()
        .filter_map(|arg| {
            let Some(list) = disable_list(&arg) else {
                return Some(arg);
            };
            let kept: Vec<&str> = list
                .split(',')
                .map(|entry| entry.trim_matches(chromium_whitespace))
                .filter(|entry| {
                    !entry.is_empty() && entry.is_ascii() && feature_name(entry) != feature
                })
                .collect();
            (!kept.is_empty()).then(|| format!("--disable-features={}", kept.join(",")))
        })
        .collect()
}

pub fn well_formed_enable_entry(entry: &str) -> bool {
    let trimmed = |text: &str| text.trim_matches(chromium_whitespace).to_owned();
    let at_most_one = |text: &str, separator: char| text.matches(separator).count() <= 1;
    let head = entry.split(':').next().unwrap_or_default();
    let name_and_study = head.split('.').next().unwrap_or_default();
    entry.is_ascii()
        && at_most_one(entry, ':')
        && !trimmed(head).is_empty()
        && at_most_one(head, '.')
        && !trimmed(name_and_study).is_empty()
        && at_most_one(name_and_study, '<')
}

pub fn drop_malformed_enables(args: Vec<String>) -> Vec<String> {
    let mut terminated = false;
    args.into_iter()
        .filter_map(|arg| {
            if terminated || arg == "--" {
                terminated = true;
                return Some(arg);
            }
            let (kind, list, keep): (&str, &str, fn(&str) -> bool) =
                if let Some(list) = enable_list(&arg) {
                    ("enable", list, well_formed_enable_entry)
                } else if let Some(list) = disable_list(&arg) {
                    ("disable", list, str::is_ascii)
                } else {
                    return Some(arg);
                };
            let kept: Vec<&str> = list
                .split(',')
                .map(|entry| entry.trim_matches(chromium_whitespace))
                .filter(|entry| !entry.is_empty() && keep(entry))
                .collect();
            (!kept.is_empty()).then(|| format!("--{kind}-features={}", kept.join(",")))
        })
        .collect()
}

pub fn merge_feature_lists(args: &[String]) -> Vec<String> {
    let mut switches = Vec::new();
    let mut positional = Vec::new();
    let mut entries: Vec<(bool, &str)> = Vec::new();
    let mut terminated = false;
    for arg in args {
        if terminated || arg == "--" {
            terminated = true;
            positional.push(arg.clone());
            continue;
        }
        let (enable, list) = if let Some(list) = arg.strip_prefix("--enable-features=") {
            (true, list)
        } else if let Some(list) = arg.strip_prefix("--disable-features=") {
            (false, list)
        } else {
            switches.push(arg.clone());
            continue;
        };
        entries.extend(
            list.split(',')
                .filter(|entry| !entry.is_empty())
                .map(|entry| (enable, entry)),
        );
    }
    let mut decided = HashSet::new();
    let mut enabled = Vec::new();
    let mut disabled = Vec::new();
    for &(enable, entry) in entries.iter().rev() {
        if decided.insert(feature_name(entry)) {
            if enable {
                enabled.push(entry)
            } else {
                disabled.push(entry)
            }
        }
    }
    enabled.reverse();
    disabled.reverse();
    if !enabled.is_empty() {
        switches.push(format!("--enable-features={}", enabled.join(",")));
    }
    if !disabled.is_empty() {
        switches.push(format!("--disable-features={}", disabled.join(",")));
    }
    switches.extend(positional);
    switches
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn everything_after_a_literal_double_dash_stays_positional_and_last() {
        let mut options = LaunchOptions::new("/tmp/scratch/Chromium");
        options.mock_keychain = true;
        options.scratch_data_dir = true;
        options.remote_debugging_port = Some(9333);
        options.extra_switches = strings(&[
            "--v=1",
            "--",
            "-use-fake-ui-for-media-stream",
            "--user-data-dir=/elsewhere",
            "https://example.test/",
        ]);
        let args = options.to_args();
        let end = args
            .iter()
            .position(|a| a == "--")
            .expect("the terminator reaches Chromium");
        assert_eq!(
            &args[end..],
            &strings(&["--", "https://example.test/"])[..],
            "nothing of ours lands after the terminator, and nothing that reads as a switch follows it, since a relaunch rebuilds argv from GetArgs without the terminator"
        );
        assert!(args[..end].contains(&"--remote-debugging-port=9333".to_string()));
        assert!(args[..end].contains(&"--v=1".to_string()));
    }

    #[test]
    fn every_switch_that_grants_or_picks_for_the_user_is_an_auto_accept() {
        let granting = [
            "allow-http-screen-capture",
            "auto-accept-browser-signin-for-tests",
            "auto-accept-camera-and-microphone-capture",
            "auto-accept-this-tab-capture",
            "auto-grant-captured-surface-control-prompt",
            "auto-grant-email-verification-permission-for-testing",
            "auto-select-desktop-capture-source",
            "auto-select-screen-capture-source",
            "auto-select-tab-capture-source-by-title",
            "auto-select-window-capture-source-by-title",
            "use-fake-ui-for-digital-identity",
            "use-fake-ui-for-fedcm",
            "use-fake-ui-for-media-stream",
            "auto-select-a-future-picker",
            "auto-grant-a-future-prompt",
        ];
        for name in granting {
            for spelled in [
                format!("--{name}"),
                format!("-{name}"),
                format!("--{name}=Entire screen"),
                format!(" \t--{name}"),
                format!("--{}", name.to_uppercase()),
            ] {
                assert!(is_auto_accept_switch(&spelled), "{spelled:?} passes");
            }
        }
        for kept in [
            "--auto-reject-capture",
            "--auto-reject-this-tab-capture",
            "--auto-open-devtools-for-tabs",
            "--use-fake-device-for-media-stream",
            "--allow-http-screen-capturex",
            "--v=1",
            "auto-accept-camera-and-microphone-capture",
        ] {
            assert!(!is_auto_accept_switch(kept), "{kept:?} is refused");
        }
    }

    fn disabled_features(args: &[String]) -> Vec<String> {
        args.iter()
            .filter_map(|arg| arg.strip_prefix("--disable-features="))
            .flat_map(|list| list.split(','))
            .map(str::to_owned)
            .collect()
    }

    fn hidden_test_launch() -> LaunchOptions {
        let mut options = LaunchOptions::new("/tmp/scratch/Chromium");
        options.background = true;
        options.scratch_data_dir = true;
        options.mock_keychain = true;
        options
    }

    #[test]
    fn page_full_screen_without_a_key_window_needs_every_part_of_the_hidden_test_gate() {
        let mut asked = hidden_test_launch();
        asked.page_full_screen_without_key_window = true;
        assert!(asked.allows_page_full_screen_without_key_window());
        assert!(
            disabled_features(&asked.to_args()).contains(&UNFOCUSED_FULL_SCREEN_REFUSAL.to_owned())
        );
        let gates: [fn(&mut LaunchOptions); 4] = [
            |o| o.page_full_screen_without_key_window = false,
            |o| o.background = false,
            |o| o.scratch_data_dir = false,
            |o| o.mock_keychain = false,
        ];
        for close in gates {
            let mut options = asked.clone();
            close(&mut options);
            assert!(!options.allows_page_full_screen_without_key_window());
            assert!(
                !disabled_features(&options.to_args())
                    .contains(&UNFOCUSED_FULL_SCREEN_REFUSAL.to_owned())
            );
        }
    }

    fn enabled_features(args: &[String]) -> Vec<String> {
        args.iter()
            .filter_map(|arg| arg.strip_prefix("--enable-features="))
            .flat_map(|list| list.split(','))
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn ardia_switch_values_are_case_insensitive_and_the_last_valid_one_wins() {
        for (text, expected) in [
            ("memoryTuning=off", Some(false)),
            ("MEMORYTUNING=0", Some(false)),
            ("memorytuning=FALSE", Some(false)),
            ("memoryTuning=on", Some(true)),
            ("MemoryTuning=1", Some(true)),
            ("other=off,memoryTuning=off", Some(false)),
            ("memoryTuning=off,memoryTuning=on", Some(true)),
            ("memoryTuning=off,memoryTuning=bad", Some(false)),
            ("memoryTuning=bad", None),
            ("memoryTuning", None),
            ("other=off", None),
        ] {
            assert_eq!(switch_value(text, MEMORY_TUNING_SWITCH), expected, "{text}");
        }
    }

    #[test]
    fn tuned_launch_carries_only_verified_memory_bounds() {
        let mut launch = hidden_test_launch();
        launch.memory_tuning = true;
        let args = launch.to_args();
        let enabled = enabled_features(&args);
        for entry in [
            "HoldCompositorWhileOccluded:hold_for/120s",
            "ReclaimPrepaintTilesWhenIdle",
            "ReclaimOldPrepaintTiles",
            "EvictionUnlocksResources",
            "BackForwardCacheSize:cache_size/1",
            "BackForwardCacheTimeToLiveControl:time_to_live_seconds/180",
            "KillSpareRenderOnMemoryPressure",
        ] {
            assert!(enabled.contains(&entry.to_owned()), "{entry}: {args:?}");
        }
        assert!(args.contains(&"--force-gpu-mem-discardable-limit-mb=128".to_owned()));
        assert!(args.contains(&"--js-flags=--no-memory-reducer".to_owned()));
        assert!(
            !args
                .iter()
                .any(|arg| arg.contains("memory-reducer-gc-count"))
        );
        for built_in in TUNED_FEATURES.split(',') {
            assert!(well_formed_enable_entry(built_in), "{built_in}");
        }
    }

    #[test]
    fn the_previous_baseline_keeps_v8s_memory_reducer_off_without_the_new_bounds() {
        let mut launch = hidden_test_launch();
        launch.memory_tuning = false;
        let args = launch.to_args();
        assert!(args.contains(&"--js-flags=--no-memory-reducer".to_owned()));
        assert!(!args.contains(&"--force-gpu-mem-discardable-limit-mb=128".to_owned()));
        for entry in TUNED_FEATURES.split(',') {
            assert!(
                !enabled_features(&args).contains(&entry.to_owned()),
                "{entry}"
            );
        }
    }

    #[test]
    fn outside_the_gate_the_unfocused_refusal_is_enabled_explicitly() {
        let options = hidden_test_launch();
        let args = options.to_args();
        assert!(enabled_features(&args).contains(&UNFOCUSED_FULL_SCREEN_REFUSAL.to_owned()));
        let mut asked = hidden_test_launch();
        asked.page_full_screen_without_key_window = true;
        asked.passthrough = strings(&["--", "page.html"]);
        let args = asked.to_args();
        let terminator = args.iter().position(|arg| arg == "--").expect("kept");
        let disabled = args
            .iter()
            .position(|arg| {
                arg.starts_with("--disable-features=")
                    && arg.contains(UNFOCUSED_FULL_SCREEN_REFUSAL)
            })
            .expect("the gate's switch is there");
        assert!(disabled < terminator, "{args:?}");
    }

    #[test]
    fn a_malformed_forwarded_enable_cant_empty_the_enable_list() {
        let mut options = hidden_test_launch();
        options.passthrough = strings(&["--enable-features=Bad:a:b,Worse<x<y,Fine"]);
        let enabled = enabled_features(&options.to_args());
        assert!(enabled.contains(&UNFOCUSED_FULL_SCREEN_REFUSAL.to_owned()));
        assert!(enabled.contains(&"Fine".to_owned()));
        assert!(
            !enabled
                .iter()
                .any(|entry| entry.starts_with("Bad") || entry.starts_with("Worse"))
        );
        for good in [
            "A",
            "*A",
            "A<Study",
            "A<Study.Group",
            "A:p/v",
            "A<S.G:p/v/q/w",
            "A<:p/v",
        ] {
            assert!(well_formed_enable_entry(good), "{good}");
        }
        for bad in [
            "A:b:c",
            "A<S<T",
            "A<S.G.H",
            "A.B.C",
            "Café",
            ":p/v",
            " :p",
            ".G",
            "\u{b}.G:p",
        ] {
            assert!(!well_formed_enable_entry(bad), "{bad}");
        }
        for built_in in ENABLED_FEATURES.split(',') {
            assert!(well_formed_enable_entry(built_in), "{built_in}");
        }
    }

    #[test]
    fn a_vertical_tab_reads_as_chromium_reads_it() {
        let mut options = hidden_test_launch();
        options.passthrough = strings(&[
            "\u{b}--disable-features=SuppressFullscreenFromUnfocusedView",
            "\u{b}--",
            "page.html",
        ]);
        let args = options.to_args();
        let terminator = args.iter().position(|arg| arg == "--").expect("trimmed");
        for (at, arg) in args.iter().enumerate() {
            if arg.contains("-features=") {
                assert!(at < terminator, "{args:?}");
            }
        }
        assert!(
            disabled_features(&args)
                .iter()
                .all(|entry| feature_name(entry) != UNFOCUSED_FULL_SCREEN_REFUSAL),
            "{args:?}"
        );
        assert!(is_reserved_switch("\u{b}--user-data-dir=/elsewhere"));
    }

    #[test]
    fn a_non_ascii_enable_entry_cant_void_the_enable_switch() {
        let mut options = hidden_test_launch();
        options.passthrough = strings(&[
            "--enable-features=Café,Fine",
            "--disable-features=Naïve,Plain",
        ]);
        let args = options.to_args();
        let enable = args
            .iter()
            .find(|arg| arg.starts_with("--enable-features="))
            .expect("enabled");
        assert!(enable.is_ascii(), "{enable}");
        assert!(
            args.iter()
                .all(|arg| !arg.contains("-features=") || arg.is_ascii())
        );
        assert!(disabled_features(&args).contains(&"Plain".to_owned()));
        assert!(enabled_features(&args).contains(&UNFOCUSED_FULL_SCREEN_REFUSAL.to_owned()));
    }

    #[test]
    fn outside_the_gate_no_seed_or_trial_switch_reaches_chromium() {
        let mut options = hidden_test_launch();
        options.passthrough = strings(&[
            "--accept-empty-variations-seed-signature",
            "--variations-test-seed-path=/tmp/seed",
            "--enable-field-trial-config",
            "--force-fieldtrials=A/B",
            "-force-fieldtrial-params=A.B:p/v",
        ]);
        let args = options.to_args();
        assert!(!args.iter().any(|arg| is_seed_switch(arg)), "{args:?}");
        options.page_full_screen_without_key_window = true;
        assert!(
            options
                .to_args()
                .iter()
                .any(|arg| arg == "--enable-field-trial-config"),
            "a test build's hidden gate may still use them"
        );
    }

    #[test]
    fn a_padded_user_data_dir_switch_is_still_reserved() {
        assert!(is_reserved_switch("  --user-data-dir=/elsewhere "));
        assert!(is_reserved_switch("\t-user-data-dir=/elsewhere"));
    }

    #[test]
    fn switches_from_outside_the_gate_cant_turn_the_unfocused_refusal_off() {
        let mut options = hidden_test_launch();
        options.extra_switches = strings(&[
            "--disable-features=SuppressFullscreenFromUnfocusedView",
            "--disable-features=Kept,SuppressFullscreenFromUnfocusedView<Trial",
            "  --disable-features=Spaced, SuppressFullscreenFromUnfocusedView ",
            "-disable-features=* SuppressFullscreenFromUnfocusedView",
        ]);
        options.passthrough =
            strings(&["--disable-features=SuppressFullscreenFromUnfocusedView:param/1,Other"]);
        let args = options.to_args();
        let disabled = disabled_features(&args);
        assert!(
            disabled
                .iter()
                .all(|entry| feature_name(entry) != UNFOCUSED_FULL_SCREEN_REFUSAL),
            "{args:?}"
        );
        assert!(disabled.contains(&"Kept".to_owned()));
        assert!(disabled.contains(&"Other".to_owned()));
        assert!(disabled.contains(&"Spaced".to_owned()));
        assert!(enabled_features(&args).contains(&UNFOCUSED_FULL_SCREEN_REFUSAL.to_owned()));
        let mut padded = hidden_test_launch();
        padded.passthrough = strings(&[
            "\u{a0}--",
            "--disable-features=SuppressFullscreenFromUnfocusedView",
            " -- ",
            "--disable-features=SuppressFullscreenFromUnfocusedView",
        ]);
        let args = padded.to_args();
        assert!(
            disabled_features(&args)
                .iter()
                .all(|entry| feature_name(entry) != UNFOCUSED_FULL_SCREEN_REFUSAL),
            "{args:?}"
        );
        let terminator = args
            .iter()
            .position(|arg| arg == "--")
            .expect("trimmed as Chromium does");
        let enable = args
            .iter()
            .position(|arg| arg.starts_with("--enable-features="))
            .expect("enabled");
        assert!(enable < terminator, "{args:?}");
    }

    #[test]
    fn every_spelling_of_user_data_dir_is_reserved() {
        for spelling in [
            "--user-data-dir=/live",
            "--user-data-dir",
            "-user-data-dir=/live",
            "-user-data-dir",
            "--user-data-dir=",
        ] {
            assert!(is_reserved_switch(spelling), "{spelling}");
        }
        for kept in [
            "--user-data-dir-like=x",
            "user-data-dir",
            "--profile-directory=Default",
            "-",
            "--",
        ] {
            assert!(!is_reserved_switch(kept), "{kept}");
        }
        let mut options = LaunchOptions::new("/data/Chromium");
        options.mock_keychain = true;
        options.passthrough = strings(&[
            "https://a.example/",
            "--",
            "--user-data-dir=/after",
            "-user-data-dir=/after",
        ]);
        let args = options.to_args();
        let dirs: Vec<&String> = args
            .iter()
            .filter(|arg| arg.trim_start_matches('-').starts_with("user-data-dir"))
            .collect();
        assert_eq!(dirs, vec!["--user-data-dir=/data/Chromium"], "{args:?}");
    }

    #[test]
    fn only_the_apps_own_user_data_dir_reaches_chromium() {
        for scratch in [false, true] {
            let mut options = LaunchOptions::new("/data/Chromium");
            options.mock_keychain = scratch;
            options.extra_switches =
                strings(&["--user-data-dir=/live/Chromium", "--user-data-dir"]);
            options.passthrough = strings(&["--user-data-dir=/other", "--user-data-dir-like=kept"]);
            let args = options.to_args();
            let dirs: Vec<&String> = args
                .iter()
                .filter(|arg| arg.starts_with("--user-data-dir"))
                .collect();
            let expected = if scratch {
                vec![
                    "--user-data-dir=/data/Chromium",
                    "--user-data-dir-like=kept",
                ]
            } else {
                vec!["--user-data-dir=/data/Chromium"]
            };
            assert_eq!(dirs, expected, "scratch {scratch}: {args:?}");
        }
    }

    #[test]
    fn later_feature_switches_win_per_feature() {
        let merged = merge_feature_lists(&strings(&[
            "--enable-features=A,B:x/1",
            "--foo",
            "--disable-features=B,C",
            "--enable-features=C<Trial,*D",
            "--",
            "--enable-features=Z",
        ]));
        assert_eq!(
            merged,
            strings(&[
                "--foo",
                "--enable-features=A,C<Trial,*D",
                "--disable-features=B",
                "--",
                "--enable-features=Z"
            ])
        );
    }

    #[test]
    fn an_installed_launch_drops_forwarded_keychain_and_debugging_switches() {
        let mut options =
            LaunchOptions::new("/Users/x/Library/Application Support/com.ardia.browser/Chromium");
        options.mock_keychain = false;
        options.extra_switches = strings(&[
            "--use-mock-keychain",
            "--remote-debugging-port=9222",
            "--remote-allow-origins=*",
            "--enable-features=Extra",
        ]);
        let args = options.to_args();
        assert!(!args.iter().any(|arg| arg == "--use-mock-keychain"));
        assert!(!args.iter().any(|arg| arg.starts_with("--remote-")));
        assert!(
            args.contains(&"--enable-features=Extra".to_string())
                || args.iter().any(|arg| arg.contains("Extra"))
        );
    }

    #[test]
    fn background_scratch_launch_carries_the_test_switches() {
        let mut options = LaunchOptions::new("/tmp/scratch/Chromium");
        options.background = true;
        options.mock_keychain = true;
        options.scratch_data_dir = true;
        options.remote_debugging_port = Some(9333);
        options.extra_switches =
            strings(&["--use-fake-ui-for-media-stream", "--enable-features=Extra"]);
        options.passthrough = strings(&[
            "-NSDocumentRevisionsDebugMode",
            "YES",
            "--ardia-secret",
            "--v=1",
            "-psn_0_1",
        ]);
        let args = options.to_args();
        assert_eq!(args[0], "Ardia");
        assert!(args.contains(&"--user-data-dir=/tmp/scratch/Chromium".to_string()));
        assert!(args.contains(&"--use-mock-keychain".to_string()));
        assert!(args.contains(&"--mute-audio".to_string()));
        assert!(args.contains(&"--disable-backgrounding-occluded-windows".to_string()));
        assert!(args.contains(&"--ardia-background".to_string()));
        assert!(args.contains(&"--remote-debugging-port=9333".to_string()));
        assert!(args.contains(&"--v=1".to_string()));
        assert!(!args.iter().any(|a| a.contains("fake-ui")
            || a.contains("ardia-secret")
            || a.contains("NSDocument")
            || a == "YES"));
        assert!(!args.iter().any(|a| a.starts_with("-psn_")));
        let enabled: Vec<_> = args
            .iter()
            .filter(|a| a.starts_with("--enable-features="))
            .collect();
        assert_eq!(enabled.len(), 1);
        assert!(enabled[0].ends_with(",Extra"));
    }

    #[test]
    fn instance_flags_read_bare_keys_and_values_among_other_entries() {
        let list = Some("jsLocation=a:1, allowAudio,downloadsDir=/x");
        assert!(instance_flag(list, "allowAudio"));
        assert!(!instance_flag(list, "allowOcclusion"));
        assert!(instance_flag(Some("allowOcclusion=1"), "allowOcclusion"));
        assert!(!instance_flag(Some("allowOcclusion=0"), "allowOcclusion"));
        assert!(!instance_flag(Some("allowAudioX"), "allowAudio"));
        assert!(!instance_flag(None, "allowAudio"));
    }

    #[test]
    fn instance_flags_take_the_old_apps_false_words_and_the_last_entry() {
        assert!(!instance_flag(Some("allowAudio=off"), "allowAudio"));
        assert!(!instance_flag(Some("allowAudio=false"), "allowAudio"));
        assert!(!instance_flag(
            Some("allowAudio,allowAudio=0"),
            "allowAudio"
        ));
        assert!(instance_flag(Some("allowAudio=0,allowAudio"), "allowAudio"));
        assert!(instance_flag(Some("allowAudio=on"), "allowAudio"));
    }

    #[test]
    fn a_background_launch_allowed_audio_keeps_sound_and_occlusion() {
        let mut options = hidden_test_launch();
        options.allow_audio = true;
        options.allow_occlusion = true;
        let args = options.to_args();
        assert!(!args.contains(&"--mute-audio".to_string()));
        assert!(!args.contains(&"--disable-backgrounding-occluded-windows".to_string()));
        assert!(args.contains(&"--ardia-background".to_string()));
    }

    #[test]
    fn installed_launch_ignores_debugging_and_passthrough() {
        let mut options = LaunchOptions::new("/Users/x/Library/Application Support/Ardia/Chromium");
        options.remote_debugging_port = Some(9222);
        options.passthrough = strings(&["--remote-debugging-port=1"]);
        let args = options.to_args();
        assert!(
            !args
                .iter()
                .any(|a| a.starts_with("--remote-debugging-port"))
        );
        assert!(!args.contains(&"--use-mock-keychain".to_string()));
        assert!(!args.contains(&"--mute-audio".to_string()));
        assert!(!args.contains(&"--ardia-background".to_string()));
    }
}

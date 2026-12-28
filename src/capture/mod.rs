//! Captures the screen and the computer's sound, without Discord, this app and the apps the person left out.

use std::{collections::BTreeSet, sync::Mutex, time::Duration};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{Capture, Sound, start, start_sound, watch_apps};
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{Capture, Sound, start, start_sound, watch_apps};

/// What can happen while sharing.
pub enum Event {
    /// The person stopped through the system or closed the shared window, or something failed.
    Ended(anyhow::Result<()>),
    /// The screen goes out, but some of the computer's sound could not be captured.
    NoSound,
}

/// Programs whose sound is never shared: Discord, its alternative clients, mixers that play back every
/// program's sound together (Discord would come along), and this app, because a second copy watching on the
/// same computer would send the sound back forever.
const BLOCKED: [&str; 12] = [
    env!("CARGO_PKG_NAME"),
    "discord",
    "vesktop",
    "vencord",
    "webcord",
    "legcord",
    "armcord",
    "equibop",
    "dorion",
    "webrtc voiceengine",
    "easyeffects",
    "voicemeeter",
];

/// Apps the person chose to leave out. Changes also apply to a share in progress.
static LEFT_OUT: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// An app with sound open, for the settings screen.
#[derive(Clone)]
pub struct App {
    pub name: String,
    /// Left out no matter what the person chooses.
    pub always_out: bool,
    /// How loud it is right now, from 0 to 1.
    pub level: f32,
}

/// How often `watch_apps` reports. PipeWire can take up to 46 ms to deliver sound: any faster would show false gaps.
const TICK: Duration = Duration::from_millis(50);

fn is_always_out(program: &str) -> bool {
    let program = program.to_lowercase();
    BLOCKED.iter().any(|name| program.contains(name))
}

pub fn is_left_out(program: &str) -> bool {
    LEFT_OUT.lock().unwrap().iter().any(|name| name.eq_ignore_ascii_case(app_name(program)))
}

fn is_blocked(program: &str) -> bool {
    is_always_out(program) || is_left_out(program)
}

pub fn leave_out(app: &str, out: bool) {
    let mut left_out = LEFT_OUT.lock().unwrap();
    left_out.retain(|name| !name.eq_ignore_ascii_case(app));
    if out {
        left_out.insert(app.into());
    }
}

pub fn left_out() -> BTreeSet<String> {
    LEFT_OUT.lock().unwrap().clone()
}

fn app_name(program: &str) -> &str {
    program.strip_suffix(".exe").unwrap_or(program)
}

/// A Windows process: (pid, parent's pid, executable name).
#[cfg(any(windows, test))]
pub type Process = (u32, u32, String);

/// Windows captures sound by process tree. Picks which trees to capture, given who has audio open:
/// never a tree inside another one, and never one that contains Discord, this app or one the person left out.
#[cfg(any(windows, test))]
pub fn trees_to_capture(playing: &[u32], processes: &[Process], own: u32) -> Vec<u32> {
    let ancestors = |pid: u32| {
        // Windows reuses pids, so the chain of "parents" can go in circles.
        let mut chain = Vec::new();
        let mut current = pid;
        while let Some((_, parent, _)) = processes.iter().find(|p| p.0 == current) {
            if *parent == 0 || *parent == pid || chain.contains(parent) {
                break;
            }
            chain.push(*parent);
            current = *parent;
        }
        chain
    };
    let unwanted: Vec<u32> = processes.iter().filter(|p| p.0 == own || is_blocked(&p.2)).map(|p| p.0).collect();
    let mut result: Vec<u32> = playing
        .iter()
        .copied()
        .filter(|pid| processes.iter().any(|p| p.0 == *pid) && !unwanted.contains(pid))
        .filter(|pid| !unwanted.iter().any(|other| ancestors(*other).contains(pid)))
        .collect();
    result.sort();
    result.dedup();
    let candidates = result.clone();
    result.retain(|pid| !ancestors(*pid).iter().any(|a| candidates.contains(a)));
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_discord_and_this_app_under_any_name() {
        for name in [
            "Discord",
            "Discord.exe",
            "DiscordCanary",
            "com.discordapp.Discord",
            "vesktop.bin",
            "WEBRTC VoiceEngine",
            "PipeWire ALSA [can-you-see-my-screen]",
        ] {
            assert!(is_blocked(name), "{name}");
        }
        for name in ["zen", "firefox.exe", "Minecraft", "vlc", ""] {
            assert!(!is_blocked(name), "{name}");
        }
    }

    #[test]
    fn leaves_out_exactly_the_chosen_app() {
        leave_out("Tunes", true);
        assert!(is_blocked("tunes") && is_blocked("Tunes.exe") && !is_blocked("tunes-helper"));
        let processes = [(10, 1, "launcher.exe".into()), (11, 10, "Tunes.exe".into()), (12, 10, "game.exe".into())];
        assert_eq!(trees_to_capture(&[10, 11, 12], &processes, 99), [12]); // the launcher's tree would bring it along
        leave_out("tunes", false);
        assert!(!is_blocked("Tunes"));
    }

    #[test]
    fn windows_trees_never_include_discord_or_ourselves() {
        let p = |pid, parent, name: &str| (pid, parent, name.to_string());
        let processes = [
            p(10, 1, "explorer.exe"),
            p(20, 10, "Discord.exe"),
            p(21, 20, "Discord.exe"),
            p(30, 10, "renamed.exe"),               // ourselves
            p(31, 10, "can-you-see-my-screen.exe"), // a second copy
            p(40, 10, "chrome.exe"),
            p(41, 40, "chrome.exe"),
            p(50, 10, "steam.exe"),
            p(51, 50, "game.exe"),
            p(60, 61, "a.exe"), // reused pids: each is the "parent" of the other
            p(61, 60, "b.exe"),
        ];
        let pick = |playing: &[u32]| trees_to_capture(playing, &processes, 30);
        assert_eq!(pick(&[21, 30, 31, 41, 51]), [41, 51]);
        assert_eq!(pick(&[50, 51]), [50]); // the game already comes inside Steam's tree
        assert_eq!(pick(&[10, 41]), [41]); // Explorer's tree would bring Discord along
        assert_eq!(pick(&[60, 99, 0]), [60]);
    }
}

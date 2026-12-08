//! niri-session-restore: save and restore niri window layouts.
//!
//! Save the exact layout (workspaces, column order, sizes, floating positions) and
//! restore it later: reuses open windows, spawns missing apps, then places everything.

mod desktop;
mod hooks;
mod niri;
mod restore;
mod snapshot;
mod util;

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "niri-session-restore",
    version,
    about = "Save/restore niri window layouts: order, sizes, floating positions"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Save the current layout to the state file.
    Save {
        /// Snapshot path (default: $XDG_STATE_HOME/niri-session-restore/session.json).
        #[arg(long)]
        file: Option<PathBuf>,
        /// Also save full command lines and working directories (they may contain secrets).
        #[arg(long)]
        include_context: bool,
    },
    /// Restore a saved layout: spawn missing apps, then move/resize/order windows.
    Restore {
        /// Snapshot path (default: $XDG_STATE_HOME/niri-session-restore/session.json).
        #[arg(long)]
        file: Option<PathBuf>,
        /// Replay the snapshot's argv/cwd (unsafe for untrusted --file snapshots).
        #[arg(long)]
        allow_saved_commands: bool,
        /// Only print what would happen, change nothing.
        #[arg(long)]
        dry_run: bool,
        /// Seconds to wait for spawned apps to open their windows (all apps waited in parallel).
        #[arg(long, default_value_t = 20)]
        timeout: u64,
        /// Never launch anything; only move windows that are already open.
        #[arg(long)]
        no_spawn: bool,
        /// Shell command to run in the background after a successful restore (repeatable).
        #[arg(long = "post-hook")]
        post_hook: Vec<String>,
        /// Do not run the post-restore hooks.
        #[arg(long)]
        no_hooks: bool,
        /// Where hook output goes (default: $XDG_STATE_HOME/niri-session-restore/hooks.log).
        #[arg(long = "hook-log")]
        hook_log: Option<PathBuf>,
        /// Print every step.
        #[arg(long, short)]
        verbose: bool,
    },
    /// Show niri/session status.
    Status {
        /// Snapshot path (default: $XDG_STATE_HOME/niri-session-restore/session.json).
        #[arg(long)]
        file: Option<PathBuf>,
    },
}

fn main() {
    if let Err(err) = run() {
        eprintln!("error: {err:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Save { file, include_context } => {
            let private_dir = file.is_none();
            let path = file.unwrap_or_else(snapshot::default_state_path);
            let mut niri = niri::Niri::connect()?;
            let snap = snapshot::capture(&mut niri, include_context)?;
            snapshot::save_to(&snap, &path, private_dir)?;
            let tiled = snap
                .windows
                .iter()
                .filter(|w| matches!(w.placement, snapshot::Placement::Tiled { .. }))
                .count();
            println!(
                "saved {} window(s) ({} tiled, {} floating) to {}",
                snap.windows.len(),
                tiled,
                snap.windows.len() - tiled,
                path.display()
            );
            Ok(())
        }
        Command::Restore {
            file,
            allow_saved_commands,
            dry_run,
            timeout,
            no_spawn,
            post_hook,
            no_hooks,
            hook_log,
            verbose,
        } => {
            // A foreign --file must not launch anything unless the user opts in; --no-spawn still wins.
            let no_spawn = no_spawn || (file.is_some() && !allow_saved_commands);
            let replay_saved = allow_saved_commands || file.is_none();
            let path = file.unwrap_or_else(snapshot::default_state_path);
            let snap = snapshot::load_from(&path)?;
            let opts = restore::RestoreOpts {
                dry_run,
                no_spawn,
                allow_saved_commands: replay_saved,
                timeout: Duration::from_secs(timeout),
                verbose,
            };
            restore::run(&snap, &opts)?;

            if no_hooks {
                if !post_hook.is_empty() {
                    eprintln!("--no-hooks given, ignoring {} --post-hook command(s)", post_hook.len());
                }
                return Ok(());
            }
            let jobs = hooks::plan(&post_hook);
            hooks::run(&jobs, dry_run, hook_log.as_deref())
        }
        Command::Status { file } => {
            let path = file.unwrap_or_else(snapshot::default_state_path);
            let mut niri = niri::Niri::connect()?;
            let version = niri.version().context("cannot query niri version")?;
            let windows = niri.windows()?;
            let workspaces = niri.workspaces()?;
            let outputs = niri.outputs()?;
            println!("niri: {version}");
            println!(
                "outputs: {}  workspaces: {}  windows: {}",
                outputs.len(),
                workspaces.len(),
                windows.len()
            );
            println!("state file: {}", path.display());
            println!("post-hooks: {}", hooks::describe_sources());
            if path.exists() {
                match snapshot::load_from(&path) {
                    Ok(snap) => {
                        let age = util::now_secs().saturating_sub(snap.created_at);
                        println!(
                            "snapshot: {} window(s), {} output(s), {}s old",
                            snap.windows.len(),
                            snap.outputs.len(),
                            age
                        );
                    }
                    Err(err) => println!("snapshot: unreadable ({err})"),
                }
            } else {
                println!("snapshot: none yet (run `niri-session-restore save`)");
            }
            Ok(())
        }
    }
}

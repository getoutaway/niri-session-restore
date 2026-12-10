//! Restore engine: spawn missing apps, move windows, rebuild column order, sizes, floating.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use niri_ipc::{
    Action, Output, PositionChange, SizeChange, Window, Workspace, WorkspaceReferenceArg,
};

use crate::desktop;
use crate::niri::Niri;
use crate::snapshot::{output_matches, OutputInfo, Placement, Snapshot, WinState, WsRef};
use crate::util;

#[derive(Clone, Debug)]
struct MappedOutput {
    name: String,
    width: u32,
    height: u32,
    saved_width: u32,
    saved_height: u32,
}

#[derive(Default)]
struct OutputMap {
    targets: HashMap<String, Option<MappedOutput>>,
}

enum Target<'a> {
    Any,
    Mapped(&'a MappedOutput),
    Unavailable(String),
}

pub struct RestoreOpts {
    pub dry_run: bool,
    pub no_spawn: bool,
    pub allow_saved_commands: bool,
    pub timeout: Duration,
    pub verbose: bool,
}

struct Entry {
    saved: WinState,
    id: u64,
}

enum Pick {
    Match(u64),
    None,
    Ambiguous,
}

pub fn run(snap: &Snapshot, opts: &RestoreOpts) -> Result<()> {
    let mut niri = Niri::connect()?;
    let cur_outputs = niri.outputs()?;
    let out_map = build_output_map(&snap.outputs, &cur_outputs);

    let cur_windows = niri.windows()?;
    let cur_workspaces = niri.workspaces()?;
    let initial_ids: HashSet<u64> = cur_windows.iter().map(|w| w.id).collect();

    let mut saved = snap.windows.clone();
    saved.sort_by_key(sort_key);
    let mut app_counts: HashMap<String, usize> = HashMap::new();
    for state in &saved {
        if let Some(app_id) = &state.app_id {
            *app_counts.entry(app_id.clone()).or_default() += 1;
        }
    }

    let mut claimed: HashSet<u64> = HashSet::new();
    let mut entries: Vec<Entry> = Vec::new();
    let mut pending: Vec<WinState> = Vec::new();
    let mut planned_spawns = 0usize;
    let mut missing: Vec<String> = Vec::new();

    // 1. Match windows that are already open, and launch every missing app up front.
    //    Waiting for the apps one by one would make the restore as slow as the sum of all
    //    their startup times, so waiting happens later, for all of them in parallel.
    for state in saved {
        if let Target::Unavailable(output) = target_output(&state.workspace, &out_map) {
            missing.push(format!(
                "output {output} is unavailable or ambiguous for {}",
                describe(&state)
            ));
            continue;
        }
        let duplicated_app = state
            .app_id
            .as_ref()
            .is_some_and(|app_id| app_counts.get(app_id).copied().unwrap_or(0) > 1);
        if duplicated_app {
            match pick_existing_at_target(
                &cur_windows,
                &claimed,
                &state,
                &cur_workspaces,
                &out_map,
            ) {
                Pick::Match(id) => {
                    claimed.insert(id);
                    entries.push(Entry { saved: state, id });
                    continue;
                }
                Pick::Ambiguous => {
                    missing.push(format!(
                        "ambiguous window match on saved workspace for {}",
                        describe(&state)
                    ));
                    continue;
                }
                Pick::None => {}
            }
        }

        match pick_existing_with(
            &cur_windows,
            &claimed,
            &state,
            false,
            &initial_ids,
            duplicated_app,
        ) {
            Pick::Match(id) => {
                claimed.insert(id);
                entries.push(Entry { saved: state, id });
                continue;
            }
            Pick::Ambiguous => {
                missing.push(format!("ambiguous window match for {}", describe(&state)));
                continue;
            }
            Pick::None => {}
        }

        if opts.no_spawn {
            eprintln!("skip {} (no window, spawning disabled)", describe(&state));
            continue;
        }

        let command = match spawn_command(&state, opts.allow_saved_commands) {
            Ok(Some(command)) => command,
            Ok(None) => {
                missing.push(format!("no launch command for {}", describe(&state)));
                continue;
            }
            Err(err) => {
                missing.push(format!("cannot launch {}: {err}", describe(&state)));
                continue;
            }
        };
        let label = describe(&state);

        if opts.dry_run {
            println!("would spawn: {label}");
            planned_spawns += 1;
            continue;
        }

        if opts.verbose {
            println!("spawn: {label}");
        }
        if let Err(err) = niri
            .action(Action::SpawnSh {
                command: command.clone(),
            })
            .with_context(|| format!("spawn failed: {label}"))
        {
            eprintln!("warning: {err:#}");
            continue;
        }
        pending.push(state);
    }

    if opts.dry_run {
        if !entries.is_empty() {
            let ids: HashSet<u64> = entries.iter().map(|e| e.id).collect();
            place_groups(&mut niri, &entries, &ids, &out_map, opts)?;
        }
        println!(
            "dry run: {} window(s) matched, {} spawn(s) planned",
            entries.len(),
            planned_spawns
        );
        if !missing.is_empty() {
            for problem in &missing {
                eprintln!("warning: {problem}");
            }
            return Err(anyhow!(
                "dry run incomplete: {} problem(s) (see warnings)",
                missing.len()
            ));
        }
        return Ok(());
    }

    // 2. Place everything we can already see, without waiting for the slow starters.
    if !entries.is_empty() {
        let ids: HashSet<u64> = entries.iter().map(|e| e.id).collect();
        place_groups(&mut niri, &entries, &ids, &out_map, opts)?;
    }

    // 3. Catch up with the spawned apps: poll until the deadline and place each window as
    //    soon as it appears. Without this, an app whose window shows up after the wait (a
    //    cold Chromium, an Electron app on a slow disk) would stay on whatever workspace
    //    happened to have focus — i.e. on the wrong monitor.
    if !pending.is_empty() {
        let deadline = Instant::now() + opts.timeout;
        loop {
            std::thread::sleep(Duration::from_millis(200));
            let windows = niri.windows()?;
            let mut late: HashSet<u64> = HashSet::new();

            // Identical spawned windows are a set: pair the whole group only when the
            // number of new candidates matches the number of saved duplicates.
            let mut duplicate_groups: Vec<((String, Option<String>, bool), Vec<WinState>)> =
                Vec::new();
            let mut remaining: Vec<WinState> = Vec::new();
            let mut incomplete_duplicates: Vec<WinState> = Vec::new();
            for state in std::mem::take(&mut pending) {
                let duplicated_app = state
                    .app_id
                    .as_ref()
                    .is_some_and(|app_id| app_counts.get(app_id).copied().unwrap_or(0) > 1);
                if !duplicated_app {
                    remaining.push(state);
                    continue;
                }
                let key = (
                    state.app_id.clone().unwrap(),
                    state.title.clone(),
                    matches!(state.placement, Placement::Floating { .. }),
                );
                if let Some((_, group)) =
                    duplicate_groups.iter_mut().find(|(existing, _)| *existing == key)
                {
                    group.push(state);
                } else {
                    duplicate_groups.push((key, vec![state]));
                }
            }

            for ((_app_id, title, floating), mut group) in duplicate_groups {
                let representative = &group[0];
                let mut candidates: Vec<&Window> = windows
                    .iter()
                    .filter(|window| {
                        !claimed.contains(&window.id)
                            && !initial_ids.contains(&window.id)
                            && window.is_floating == floating
                            && window.title.as_deref() == title.as_deref()
                            && app_matches(window, representative)
                    })
                    .collect();

                if candidates.len() == group.len() {
                    group.sort_by_key(sort_key);
                    candidates.sort_by_key(|window| window.id);
                    for (state, window) in group.into_iter().zip(candidates) {
                        if opts.verbose {
                            println!("late window {} for {}", window.id, describe(&state));
                        }
                        claimed.insert(window.id);
                        late.insert(window.id);
                        entries.push(Entry {
                            saved: state,
                            id: window.id,
                        });
                    }
                } else if candidates.len() > group.len() {
                    for state in &group {
                        missing.push(format!(
                            "ambiguous late window set for {} ({} new candidates for {} saved)",
                            describe(state),
                            candidates.len(),
                            group.len()
                        ));
                    }
                } else {
                    // One or more of the identical windows has not appeared yet. Keep the
                    // whole set pending; never place a partial group.
                    incomplete_duplicates.extend(group);
                }
            }

            let mut still_open: Vec<WinState> = Vec::with_capacity(remaining.len());
            for state in remaining {
                let duplicated_app = state
                    .app_id
                    .as_ref()
                    .is_some_and(|app_id| app_counts.get(app_id).copied().unwrap_or(0) > 1);
                match pick_existing_with(
                    &windows,
                    &claimed,
                    &state,
                    true,
                    &initial_ids,
                    duplicated_app,
                ) {
                    Pick::Match(id) => {
                        if opts.verbose {
                            println!("late window {} for {}", id, describe(&state));
                        }
                        claimed.insert(id);
                        late.insert(id);
                        entries.push(Entry { saved: state, id });
                    }
                    Pick::Ambiguous => {
                        missing.push(format!("ambiguous late window match for {}", describe(&state)));
                    }
                    Pick::None => still_open.push(state),
                }
            }
            still_open.extend(incomplete_duplicates);
            pending = still_open;

            if !late.is_empty() {
                place_groups(&mut niri, &entries, &late, &out_map, opts)?;
            }

            if pending.is_empty() || Instant::now() >= deadline {
                break;
            }
        }

        for state in &pending {
            let duplicated_app = state
                .app_id
                .as_ref()
                .is_some_and(|app_id| app_counts.get(app_id).copied().unwrap_or(0) > 1);
            if duplicated_app {
                missing.push(format!(
                    "ambiguous late window set for {}: incomplete set within {}s",
                    describe(state),
                    opts.timeout.as_secs()
                ));
            } else {
                missing.push(format!(
                    "no window appeared for {} within {}s (left where the app opened it)",
                    describe(state),
                    opts.timeout.as_secs()
                ));
            }
        }
    }

    // 4. Check the result and repair anything that drifted while the apps were starting.
    let report = verify_and_repair(&mut niri, &entries, &out_map, opts)?;

    // 5. Restore focus; its failure is part of the final result.
    if let Some(focused) = entries.iter().find(|e| e.saved.focused) {
        let _ = niri.action(Action::FocusWindow { id: focused.id });
    }

    let mut problems = report.problems;
    problems.extend(missing);
    problems.extend(niri.take_action_errors());
    if !problems.is_empty() {
        for problem in &problems {
            eprintln!("warning: {problem}");
        }
        return Err(anyhow!(
            "restore incomplete: {} problem(s) (see warnings)",
            problems.len()
        ));
    }

    println!(
        "layout verified: {} window(s) on the saved workspaces, columns and sizes",
        report.checked
    );
    println!("restored {} window(s)", entries.len());

    Ok(())
}

#[derive(Default)]
struct VerifyReport {
    checked: usize,
    problems: Vec<String>,
}

/// Final check: every restored window must sit on its saved workspace, in its saved
/// column, at its saved size.
///
/// A window that an app opened late, or one whose target workspace did not exist yet on
/// the target output, can end up on the wrong workspace even though every action was
/// accepted. Failure is not fatal: the layout is re-applied once, then whatever is still
/// off is reported instead of being silently called a success.
fn verify_and_repair(
    niri: &mut Niri,
    entries: &[Entry],
    out_map: &OutputMap,
    opts: &RestoreOpts,
) -> Result<VerifyReport> {
    let mut report = VerifyReport::default();
    if entries.is_empty() {
        return Ok(report);
    }

    for attempt in 0..3 {
        // niri commits a layout change a moment after the IPC call returns, so reading
        // the windows straight away can show the previous sizes or column indexes.
        std::thread::sleep(Duration::from_millis(200));
        let windows = niri.windows()?;
        let workspaces = niri.workspaces()?;
        report.checked = entries
            .iter()
            .filter(|entry| windows.iter().any(|w| w.id == entry.id))
            .count();

        let mut drifted: Vec<&Entry> = Vec::new();
        let mut reasons: Vec<String> = Vec::new();
        for entry in entries {
            let Some(window) = windows.iter().find(|w| w.id == entry.id) else {
                reasons.push(format!(
                    "window {} ({}) disappeared before the final check",
                    entry.id,
                    describe(&entry.saved)
                ));
                continue;
            };
            if expected_workspace(&entry.saved.workspace, &workspaces, out_map).is_none() {
                reasons.push(format!(
                    "target workspace {:?} for window {} ({}) not found",
                    entry.saved.workspace,
                    entry.id,
                    describe(&entry.saved)
                ));
                continue;
            }
            let single =
                column_is_single(entries, &entry.saved.workspace, saved_col(entry));
            if let Some(reason) = drift_reason(window, entry, &workspaces, out_map, single) {
                drifted.push(entry);
                reasons.push(format!(
                    "window {} ({}) {}",
                    entry.id,
                    describe(&entry.saved),
                    reason
                ));
            }
        }

        if drifted.is_empty() || attempt == 2 {
            report.problems = reasons;
            return Ok(report);
        }

        if opts.verbose {
            println!("repair: {} window(s) drifted, re-applying layout", drifted.len());
        }

        // Re-apply the whole group of every drifted window: columns and sizes inside a
        // workspace depend on which windows are in it, so fixing one window alone can
        // leave the rest of the column order stale.
        let mut groups: Vec<WsRef> = Vec::new();
        for entry in &drifted {
            if !groups.contains(&entry.saved.workspace) {
                groups.push(entry.saved.workspace.clone());
            }
        }
        let ws_output = workspace_outputs(&workspaces);
        for ws_ref in &groups {
            let group: Vec<&Entry> = entries
                .iter()
                .filter(|e| &e.saved.workspace == ws_ref)
                .collect();
            for entry in &group {
                move_window_to_ws(
                    niri, entry, &windows, &workspaces, &ws_output, out_map, true, opts,
                );
            }
        }

        let windows = niri.windows()?;
        let workspaces = niri.workspaces()?;
        let ws_output = workspace_outputs(&workspaces);
        for ws_ref in &groups {
            let group: Vec<&Entry> = entries
                .iter()
                .filter(|e| &e.saved.workspace == ws_ref)
                .collect();
            place_group(
                niri, ws_ref, &group, &windows, &workspaces, &ws_output, out_map, opts,
            )?;
        }
    }

    Ok(report)
}

fn saved_col(entry: &Entry) -> usize {
    match entry.saved.placement {
        Placement::Tiled { col, .. } => col,
        _ => usize::MAX,
    }
}

fn column_is_single(entries: &[Entry], ws: &WsRef, col: usize) -> bool {
    entries
        .iter()
        .filter(|e| {
            &e.saved.workspace == ws
                && matches!(e.saved.placement, Placement::Tiled { col: c, .. } if c == col)
        })
        .count()
        == 1
}

/// Describe how a restored window deviates from its saved state, or `None` when it is
/// where it belongs.
fn drift_reason(
    window: &Window,
    entry: &Entry,
    workspaces: &[Workspace],
    out_map: &OutputMap,
    single_tile_column: bool,
) -> Option<String> {
    if let Some(expected) = expected_workspace(&entry.saved.workspace, workspaces, out_map) {
        if window.workspace_id != Some(expected) {
            return Some(format!(
                "is on workspace {:?}, expected {} ({:?})",
                window.workspace_id,
                expected,
                entry.saved.workspace
            ));
        }
    }

    match entry.saved.placement {
        Placement::Tiled {
            col,
            tile,
            width,
            height,
        } => {
            if window.is_floating {
                return Some("is floating, expected tiled".to_string());
            }
            if let Some((actual_col, actual_tile)) = window.layout.pos_in_scrolling_layout {
                if (actual_col, actual_tile) != (col, tile) {
                    return Some(format!(
                        "is in column {actual_col} tile {actual_tile}, expected column {col} tile {tile}"
                    ));
                }
            }
            if single_tile_column {
                let (w, h) = window.layout.window_size;
                if (w - width).abs() > 1 || (h - height).abs() > 1 {
                    return Some(format!(
                        "is {w}x{h}, expected {width}x{height}"
                    ));
                }
            }
        }
        Placement::Floating {
            x: _,
            y: _,
            width: _,
            height: _,
        } => {
            if !window.is_floating {
                return Some("is tiled, expected floating".to_string());
            }
            let Some((target_x, target_y, target_width, target_height)) =
                adapted_floating(entry, out_map)
            else {
                return None;
            };
            let (w, h) = window.layout.window_size;
            if (w - target_width).abs() > 1 || (h - target_height).abs() > 1 {
                return Some(format!(
                    "is {w}x{h}, expected {target_width}x{target_height}"
                ));
            }
            if let Some((actual_x, actual_y)) = window.layout.tile_pos_in_workspace_view {
                if (actual_x - target_x).abs() > 2.0 || (actual_y - target_y).abs() > 2.0 {
                    return Some(format!(
                        "is at ({actual_x:.0},{actual_y:.0}), expected ({target_x:.0},{target_y:.0})"
                    ));
                }
            }
        }
    }

    None
}

/// Id of the workspace a saved reference points at in the current session, if it exists.
fn expected_workspace(
    ws_ref: &WsRef,
    workspaces: &[Workspace],
    out_map: &OutputMap,
) -> Option<u64> {
    let target = match target_output(ws_ref, out_map) {
        Target::Any => None,
        Target::Mapped(mapped) => Some(mapped.name.as_str()),
        Target::Unavailable(_) => return None,
    };
    workspaces
        .iter()
        .find(|ws| {
            let output_ok = match (target, &ws.output) {
                (Some(target), Some(output)) => target == output,
                (Some(_), None) => false,
                (None, _) => true,
            };
            output_ok
                && match ws_ref {
                    WsRef::Index { idx, .. } => ws.idx == *idx,
                    WsRef::Name { name, .. } => ws.name.as_deref() == Some(name.as_str()),
                }
        })
        .map(|ws| ws.id)
}

/// Place the saved windows, grouped by their target workspace.
///
/// `only` restricts the work to groups that gained a window since the previous call, so a
/// late-starting app can be fitted into an already restored workspace without redoing the
/// whole session.
fn place_groups(
    niri: &mut Niri,
    entries: &[Entry],
    only: &HashSet<u64>,
    out_map: &OutputMap,
    opts: &RestoreOpts,
) -> Result<()> {
    let cur_windows = niri.windows()?;
    let workspaces = niri.workspaces()?;
    let ws_output = workspace_outputs(&workspaces);

    let mut groups: Vec<(WsRef, Vec<&Entry>)> = Vec::new();
    for entry in entries {
        match groups.iter_mut().find(|(ws, _)| *ws == entry.saved.workspace) {
            Some((_, list)) => list.push(entry),
            None => groups.push((entry.saved.workspace.clone(), vec![entry])),
        }
    }

    for (ws_ref, group) in &groups {
        if !group.iter().any(|entry| only.contains(&entry.id)) {
            continue;
        }
        place_group(
            niri, ws_ref, group, &cur_windows, &workspaces, &ws_output, out_map, opts,
        )?;
    }

    Ok(())
}

fn place_group(
    niri: &mut Niri,
    ws_ref: &WsRef,
    group: &[&Entry],
    cur_windows: &[Window],
    workspaces: &[Workspace],
    ws_output: &HashMap<u64, String>,
    out_map: &OutputMap,
    opts: &RestoreOpts,
) -> Result<()> {
    let reference = workspace_reference(ws_ref);

    if opts.verbose || opts.dry_run {
        println!("workspace {:?} -> {:?}", ws_ref, reference);
    }

    // 1. Move every window to its workspace (and monitor first, if needed).
    for entry in group {
        if !move_window_to_ws(
            niri, entry, cur_windows, workspaces, ws_output, out_map, false, opts,
        ) {
            return Ok(());
        }
    }

    let tiled: Vec<&Entry> = group
        .iter()
        .copied()
        .filter(|e| matches!(e.saved.placement, Placement::Tiled { .. }))
        .collect();
    let floating: Vec<&Entry> = group
        .iter()
        .copied()
        .filter(|e| matches!(e.saved.placement, Placement::Floating { .. }))
        .collect();

    if opts.dry_run {
        print_tiled_plan(&tiled);
        for entry in &floating {
            if let Placement::Floating { x, y, width, height } = entry.saved.placement {
                println!(
                    "would float window {} at ({x:.0},{y:.0}) size {width}x{height}",
                    entry.id
                );
            }
        }
        return Ok(());
    }

    order_tiled(niri, &tiled, opts.verbose)?;
    place_floating(niri, &floating, out_map)?;

    Ok(())
}

fn order_tiled(niri: &mut Niri, tiled: &[&Entry], verbose: bool) -> Result<()> {
    if tiled.is_empty() {
        return Ok(());
    }

    // Column order must come from the snapshot, never from the order in which the app
    // windows happened to show up: an app that started slowly is appended to `entries`
    // last, and using that order put a saved first column at the far right.
    let tiled = sorted_tiled(tiled);
    let ours: HashSet<u64> = tiled.iter().map(|entry| entry.id).collect();

    // Activate the target workspace and make sure the tiling layout is focused.
    if !act(niri, Action::FocusWindow { id: tiled[0].id }, "focus window") {
        eprintln!("warning: cannot focus window {}; skipping ordering", tiled[0].id);
        return Ok(());
    }
    if !act(niri, Action::FocusTiling {}, "focus tiling") {
        eprintln!("warning: cannot focus tiling; skipping ordering");
        return Ok(());
    }

    // Windows that are currently floating but were saved as tiled must go back to tiling.
    for entry in &tiled {
        act(
            niri,
            Action::MoveWindowToTiling { id: Some(entry.id) },
            "move window to tiling",
        );
    }

    let anchor_ws = window_workspace(niri, tiled[0].id)?;
    let Some(anchor_ws) = anchor_ws else {
        eprintln!("warning: window {} vanished before ordering; skipping", tiled[0].id);
        return Ok(());
    };

    // 1. Expel every stacked window so each column holds exactly one window. Only our
    // windows are expelled: a foreign stack next to them must keep its composition.
    for _ in 0..(tiled.len() * 4 + 8) {
        let windows = niri.windows()?;
        let mut columns: BTreeMap<usize, Vec<u64>> = BTreeMap::new();
        for window in windows
            .iter()
            .filter(|w| w.workspace_id == Some(anchor_ws) && !w.is_floating)
        {
            if let Some((col, _)) = window.layout.pos_in_scrolling_layout {
                columns.entry(col).or_default().push(window.id);
            }
        }
        let Some((_, ids)) = columns
            .iter()
            .find(|(_, ids)| ids.len() > 1 && ids.iter().any(|id| ours.contains(id)))
        else {
            break;
        };
        let Some(victim) = ids.iter().rev().find(|id| ours.contains(id)).copied() else {
            break;
        };
        if !act(niri, Action::FocusWindow { id: victim }, "focus window") {
            eprintln!("warning: cannot focus window {victim}; skipping ordering");
            return Ok(());
        }
        if !act(niri, Action::ExpelWindowFromColumn {}, "expel window") {
            eprintln!("warning: cannot expel window {victim}; skipping ordering");
            return Ok(());
        }
    }

    // The action may be accepted before niri reports the new layout. Re-read and refuse
    // to move columns while any of our windows still shares one with another window.
    let windows = niri.windows()?;
    let mut live_columns: BTreeMap<usize, Vec<u64>> = BTreeMap::new();
    for window in windows
        .iter()
        .filter(|w| w.workspace_id == Some(anchor_ws) && !w.is_floating)
    {
        if let Some((col, _)) = window.layout.pos_in_scrolling_layout {
            live_columns.entry(col).or_default().push(window.id);
        }
    }
    if live_columns
        .values()
        .any(|ids| ids.len() > 1 && ids.iter().any(|id| ours.contains(id)))
    {
        return Err(anyhow!(
            "window(s) still share a column with other windows after expel"
        ));
    }

    // 2. Put every window into its saved column, left to right.
    for (index, entry) in tiled.iter().enumerate() {
        if !act(niri, Action::FocusWindow { id: entry.id }, "focus window") {
            continue;
        }
        act(
            niri,
            Action::MoveColumnToIndex { index: index + 1 },
            "move column to index",
        );
        if verbose {
            println!("column {} -> window {}", index + 1, entry.id);
        }
    }

    // 3. Rebuild multi-window columns in saved tile order.
    let columns = group_columns(&tiled);
    for (position, (_col, group)) in columns.iter().enumerate() {
        let anchor = group[0].id;
        for entry in &group[1..] {
            if !act(niri, Action::FocusWindow { id: entry.id }, "focus window") {
                continue;
            }
            if !act(
                niri,
                Action::MoveColumnToIndex {
                    index: position + 2,
                },
                "move column into place",
            ) {
                continue;
            }
            if !act(niri, Action::FocusWindow { id: anchor }, "focus column") {
                continue;
            }
            act(
                niri,
                Action::ConsumeWindowIntoColumn {},
                "consume window into column",
            );
        }
    }

    apply_sizes(niri, &columns);

    Ok(())
}

/// Tiled entries in snapshot order: column first, then tile inside the column.
fn sorted_tiled<'a>(tiled: &[&'a Entry]) -> Vec<&'a Entry> {
    let mut ordered: Vec<&Entry> = tiled.to_vec();
    ordered.sort_by_key(|entry| match entry.saved.placement {
        Placement::Tiled { col, tile, .. } => (col, tile),
        _ => (usize::MAX, 0),
    });
    ordered
}

/// Sizes: width per column, height only for single-window columns
/// (niri allows one non-auto height per column).
fn apply_sizes(niri: &mut Niri, columns: &[(usize, Vec<&Entry>)]) {
    for (_col, group) in columns {
        let anchor = group[0].id;
        if let Placement::Tiled { width, height, .. } = group[0].saved.placement {
            act(
                niri,
                Action::SetWindowWidth {
                    id: Some(anchor),
                    change: SizeChange::SetFixed(width),
                },
                "set window width",
            );
            if group.len() == 1 {
                act(
                    niri,
                    Action::SetWindowHeight {
                        id: Some(anchor),
                        change: SizeChange::SetFixed(height),
                    },
                    "set window height",
                );
            }
        }
    }
}

/// Run one action; a single rejected action must not abandon the rest of the layout.
fn act(niri: &mut Niri, action: Action, what: &str) -> bool {
    match niri.action(action) {
        Ok(()) => true,
        Err(err) => {
            eprintln!("warning: {what} failed: {err:#}");
            false
        }
    }
}

/// Move one window to its saved workspace, switching monitor first when needed.
///
/// `force_monitor` re-issues the monitor move even when the cached view says the window
/// is already there; the repair pass uses it because its window list may be stale.
fn move_window_to_ws(
    niri: &mut Niri,
    entry: &Entry,
    windows: &[Window],
    workspaces: &[Workspace],
    ws_output: &HashMap<u64, String>,
    out_map: &OutputMap,
    force_monitor: bool,
    opts: &RestoreOpts,
) -> bool {
    let ws_ref = &entry.saved.workspace;
    let target = target_output(ws_ref, out_map);
    let target_name = match &target {
        Target::Unavailable(output) => {
            eprintln!(
                "warning: output {output} is unavailable or ambiguous; skipping window {}",
                entry.id
            );
            return false;
        }
        Target::Mapped(mapped) => Some(mapped.name.clone()),
        Target::Any => None,
    };
    let reference = workspace_reference(ws_ref);

    let current_output = windows
        .iter()
        .find(|w| w.id == entry.id)
        .and_then(|w| w.workspace_id)
        .and_then(|id| ws_output.get(&id))
        .cloned();

    let on_target_monitor = match (&target_name, &current_output) {
        (Some(target), Some(current)) => target == current,
        _ => false,
    };

    // Already on the saved workspace: nothing to do. Re-issuing the move would make the
    // window flicker between workspaces for no reason.
    let current_ws = windows
        .iter()
        .find(|w| w.id == entry.id)
        .and_then(|w| w.workspace_id);
    if !force_monitor
        && current_ws.is_some()
        && current_ws == expected_workspace(ws_ref, workspaces, out_map)
    {
        return true;
    }

    if opts.dry_run {
        if let Some(target) = &target_name {
            if !on_target_monitor {
                println!("would move window {} to output {}", entry.id, target);
            }
        }
        println!("would move window {} to workspace {:?}", entry.id, reference);
        return true;
    }

    if let Some(target) = &target_name {
        if force_monitor || !on_target_monitor {
            if let Err(err) = niri.action(Action::MoveWindowToMonitor {
                id: Some(entry.id),
                output: target.clone(),
            }) {
                eprintln!("warning: cannot move window {} to monitor {target}: {err:#}", entry.id);
            }
        }
    }

    if let Err(err) = niri.action(Action::MoveWindowToWorkspace {
        window_id: Some(entry.id),
        reference,
        focus: false,
    }) {
        eprintln!("warning: cannot move window {} to its workspace: {err:#}", entry.id);
    }
    true
}

fn place_floating(niri: &mut Niri, floating: &[&Entry], out_map: &OutputMap) -> Result<()> {
    for entry in floating {
        let Some((x, y, width, height)) = adapted_floating(entry, out_map) else {
            continue;
        };
        act(
            niri,
            Action::MoveWindowToFloating { id: Some(entry.id) },
            "float window",
        );
        act(
            niri,
            Action::SetWindowWidth {
                id: Some(entry.id),
                change: SizeChange::SetFixed(width),
            },
            "set window width",
        );
        act(
            niri,
            Action::SetWindowHeight {
                id: Some(entry.id),
                change: SizeChange::SetFixed(height),
            },
            "set window height",
        );
        place_floating_at(niri, entry.id, x, y)?;
    }
    Ok(())
}

/// Adapt saved logical floating geometry to the current output size. Coordinates and size
/// scale proportionally, then clamp to the available area; a smaller monitor never hides
/// the window outside the viewport.
fn adapted_floating(entry: &Entry, out_map: &OutputMap) -> Option<(f64, f64, i32, i32)> {
    let Placement::Floating {
        x,
        y,
        width,
        height,
    } = entry.saved.placement
    else {
        return None;
    };
    let mapped = match target_output(&entry.saved.workspace, out_map) {
        Target::Any => return Some((x, y, width, height)),
        Target::Mapped(mapped) => mapped,
        Target::Unavailable(_) => return None,
    };

    let (mut target_width, mut target_height) = (width, height);
    let (mut target_x, mut target_y) = (x, y);
    if mapped.saved_width > 0 && mapped.saved_height > 0 && mapped.width > 0 && mapped.height > 0
    {
        let sx = mapped.width as f64 / mapped.saved_width as f64;
        let sy = mapped.height as f64 / mapped.saved_height as f64;
        target_width = ((width as f64 * sx).round() as i32).max(1);
        target_height = ((height as f64 * sy).round() as i32).max(1);
        target_x *= sx;
        target_y *= sy;
    }

    let max_width = mapped.width.max(1) as i32;
    let max_height = mapped.height.max(1) as i32;
    target_width = target_width.clamp(1, max_width);
    target_height = target_height.clamp(1, max_height);
    target_x = target_x.clamp(0.0, (max_width - target_width).max(0) as f64);
    target_y = target_y.clamp(0.0, (max_height - target_height).max(0) as f64);
    Some((target_x, target_y, target_width, target_height))
}

/// Move a floating window to the saved tile position.
///
/// niri reports the *tile* position (which includes the window decoration offset),
/// while `move-floating-window` sets the window position, so the result can be off by
/// a constant. Measure the error and correct it once or twice.
fn place_floating_at(niri: &mut Niri, id: u64, x: f64, y: f64) -> Result<()> {
    let mut set_x = x;
    let mut set_y = y;
    for _ in 0..3 {
        act(
            niri,
            Action::MoveFloatingWindow {
                id: Some(id),
                x: PositionChange::SetFixed(set_x),
                y: PositionChange::SetFixed(set_y),
            },
            "move floating window",
        );
        let Some((actual_x, actual_y)) = floating_pos(niri, id)? else {
            return Ok(());
        };
        let dx = x - actual_x;
        let dy = y - actual_y;
        if dx.abs() < 0.5 && dy.abs() < 0.5 {
            return Ok(());
        }
        set_x += dx;
        set_y += dy;
    }
    Ok(())
}

fn floating_pos(niri: &mut Niri, id: u64) -> Result<Option<(f64, f64)>> {
    Ok(niri
        .windows()?
        .into_iter()
        .find(|w| w.id == id)
        .and_then(|w| w.layout.tile_pos_in_workspace_view))
}

fn print_tiled_plan(tiled: &[&Entry]) {
    for (col, group) in group_columns(tiled).iter().enumerate() {
        for entry in &group.1 {
            let (tile, width, height) = match entry.saved.placement {
                Placement::Tiled { tile, width, height, .. } => (tile, width, height),
                _ => (1, 0, 0),
            };
            println!(
                "would place window {} at column {} tile {} size {}x{}",
                entry.id,
                col + 1,
                tile,
                width,
                height
            );
        }
    }
}

fn group_columns<'a>(tiled: &[&'a Entry]) -> Vec<(usize, Vec<&'a Entry>)> {
    let mut columns: Vec<(usize, Vec<&Entry>)> = Vec::new();
    for entry in tiled {
        let col = match entry.saved.placement {
            Placement::Tiled { col, .. } => col,
            _ => continue,
        };
        match columns.iter_mut().find(|(c, _)| *c == col) {
            Some((_, list)) => list.push(entry),
            None => columns.push((col, vec![entry])),
        }
    }
    columns
}

/// For duplicate app ids, accept a pre-existing window only when it uniquely matches the
/// saved target workspace and placement. This keeps a repeated restore idempotent without
/// guessing between identical windows.
fn pick_existing_at_target(
    windows: &[Window],
    claimed: &HashSet<u64>,
    saved: &WinState,
    workspaces: &[Workspace],
    out_map: &OutputMap,
) -> Pick {
    let Some(title) = saved.title.as_deref() else {
        return if windows
            .iter()
            .any(|window| !claimed.contains(&window.id) && app_matches(window, saved))
        {
            Pick::Ambiguous
        } else {
            Pick::None
        };
    };
    let candidates: Vec<&Window> = windows
        .iter()
        .filter(|window| {
            !claimed.contains(&window.id)
                && app_matches(window, saved)
                && window.title.as_deref() == Some(title)
        })
        .collect();
    if candidates.is_empty() {
        return Pick::None;
    }
    let Some(target_workspace) = expected_workspace(&saved.workspace, workspaces, out_map) else {
        return Pick::Ambiguous;
    };
    let exact: Vec<u64> = candidates
        .iter()
        .filter(|window| {
            window.workspace_id == Some(target_workspace) && placement_matches(window, saved)
        })
        .map(|window| window.id)
        .collect();
    match exact.len() {
        1 => Pick::Match(exact[0]),
        // A unique title is already a safe identifier even if the window is on a foreign
        // workspace; the normal placement pass will move it to its saved target.
        0 if candidates.len() == 1 => Pick::Match(candidates[0].id),
        _ => Pick::Ambiguous,
    }
}

fn placement_matches(window: &Window, saved: &WinState) -> bool {
    match saved.placement {
        Placement::Tiled { col, tile, .. } => {
            !window.is_floating && window.layout.pos_in_scrolling_layout == Some((col, tile))
        }
        Placement::Floating {
            x,
            y,
            width,
            height,
        } => {
            if !window.is_floating {
                return false;
            }
            let (w, h) = window.layout.window_size;
            let Some((px, py)) = window.layout.tile_pos_in_workspace_view else {
                return false;
            };
            (px - x).abs() <= 2.0
                && (py - y).abs() <= 2.0
                && (w - width).abs() <= 1
                && (h - height).abs() <= 1
        }
    }
}

#[cfg(test)]
fn pick_existing(
    windows: &[Window],
    claimed: &HashSet<u64>,
    saved: &WinState,
    allow_title_only: bool,
    initial_ids: &HashSet<u64>,
) -> Pick {
    pick_existing_with(
        windows,
        claimed,
        saved,
        allow_title_only,
        initial_ids,
        false,
    )
}

fn pick_existing_with(
    windows: &[Window],
    claimed: &HashSet<u64>,
    saved: &WinState,
    allow_title_only: bool,
    initial_ids: &HashSet<u64>,
    duplicated_app: bool,
) -> Pick {
    if saved.app_id.is_none() {
        // Without an app_id only a unique title identifies a window; never pick the first one.
        let Some(title) = saved.title.as_deref() else {
            return Pick::Ambiguous;
        };
        let mut matches = windows.iter().filter(|w| {
            !claimed.contains(&w.id)
                && (!allow_title_only || !initial_ids.contains(&w.id))
                && w.title.as_deref() == Some(title)
        });
        let first = matches.next();
        return match (first, matches.next()) {
            (None, _) => Pick::None,
            (Some(window), None) => Pick::Match(window.id),
            _ => Pick::Ambiguous,
        };
    }

    let candidates: Vec<&Window> = windows
        .iter()
        .filter(|w| !claimed.contains(&w.id) && app_matches(w, saved))
        .collect();
    if candidates.is_empty() {
        if !allow_title_only {
            return Pick::None;
        }
        // A freshly spawned app can come up on another toolkit than the one that was
        // running when the snapshot was taken: Chromium sets the Wayland app id
        // "chromium" but the X11 WM_CLASS "chromium-browser". The window title still
        // identifies it, but only a window that appeared after the spawn is a candidate,
        // and only when it is unique.
        let Some(title) = saved.title.as_deref() else {
            return Pick::None;
        };
        let mut matches = windows.iter().filter(|w| {
            !claimed.contains(&w.id)
                && !initial_ids.contains(&w.id)
                && w.title.as_deref() == Some(title)
        });
        let first = matches.next();
        return match (first, matches.next()) {
            (None, _) => Pick::None,
            (Some(window), None) => Pick::Match(window.id),
            _ => Pick::Ambiguous,
        };
    }

    let candidates: Vec<&Window> = if duplicated_app {
        // Several snapshot windows share this app_id, so app_id + layout alone cannot
        // identify one safely. Require an exact title match; otherwise report ambiguity.
        let Some(title) = saved.title.as_deref() else {
            return Pick::Ambiguous;
        };
        let matches: Vec<&Window> = candidates
            .into_iter()
            .filter(|window| window.title.as_deref() == Some(title))
            .collect();
        if matches.is_empty() {
            return Pick::Ambiguous;
        }
        matches
    } else {
        candidates
    };

    let saved_floating = matches!(saved.placement, Placement::Floating { .. });

    // 1. Same title and same layout kind is the strongest signal.
    let same_title_layout: Vec<&Window> = candidates
        .iter()
        .copied()
        .filter(|w| {
            saved.title.as_deref() == w.title.as_deref() && w.is_floating == saved_floating
        })
        .collect();
    match same_title_layout.len() {
        1 => return Pick::Match(same_title_layout[0].id),
        count if count > 1 => return Pick::Ambiguous,
        _ => {}
    }

    // 2. Same title.
    let same_title: Vec<&Window> = candidates
        .iter()
        .copied()
        .filter(|w| saved.title.as_deref() == w.title.as_deref())
        .collect();
    match same_title.len() {
        1 => return Pick::Match(same_title[0].id),
        count if count > 1 => return Pick::Ambiguous,
        _ => {}
    }

    // 3. Same layout kind (floating vs tiled).
    let same_layout: Vec<&Window> = candidates
        .iter()
        .copied()
        .filter(|w| w.is_floating == saved_floating)
        .collect();
    match same_layout.len() {
        1 => return Pick::Match(same_layout[0].id),
        count if count > 1 => return Pick::Ambiguous,
        _ => {}
    }

    // 4. Any window of this app.
    match candidates.len() {
        1 => Pick::Match(candidates[0].id),
        _ => Pick::Ambiguous,
    }
}

fn app_matches(window: &Window, saved: &WinState) -> bool {
    match (&saved.app_id, &window.app_id) {
        (Some(a), Some(b)) => a == b || normalize_app_id(a) == normalize_app_id(b),
        (None, _) => true,
        (Some(_), None) => false,
    }
}

/// Compare app ids with role suffixes removed.
///
/// The same application reports a different id depending on the toolkit it ended up on:
/// Chromium is `chromium` on Wayland and `chromium-browser` on XWayland, Electron apps
/// flip between `foo` and `foo-desktop`.
fn normalize_app_id(id: &str) -> String {
    let mut id = id.to_ascii_lowercase();
    for suffix in ["-browser", "-desktop", "-bin"] {
        if let Some(stripped) = id.strip_suffix(suffix) {
            id = stripped.to_string();
        }
    }
    id
}

fn spawn_command(state: &WinState, allow_saved_commands: bool) -> Result<Option<String>> {
    let (argv, cwd) = if allow_saved_commands
        && !state.cmdline.is_empty()
        && util::is_executable(&state.cmdline[0])
    {
        (state.cmdline.clone(), state.cwd.as_deref())
    } else if let Some(app_id) = &state.app_id {
        // With --allow-saved-commands (or the local default state), an unusable saved argv
        // falls back to the locally installed .desktop entry.
        let argv = match desktop::find_exec(app_id) {
            Ok(Some(argv)) => argv,
            Ok(None) => {
                // Matching normalizes toolkit role suffixes; try the same alias before
                // falling back to the bare app id. A broken exact entry stays an error.
                let normalized = normalize_app_id(app_id);
                if normalized.as_str() != app_id.as_str() {
                    match desktop::find_exec(&normalized) {
                        Ok(Some(argv)) => argv,
                        Ok(None) => vec![app_id.clone()],
                        Err(err) => return Err(anyhow!("{err}")),
                    }
                } else {
                    vec![app_id.clone()]
                }
            }
            Err(err) => return Err(anyhow!("{err}")),
        };
        // A saved cwd belongs to the saved process, not to the desktop entry.
        (argv, None)
    } else {
        return Ok(None);
    };
    let cwd = cwd.filter(|dir| !dir.is_empty() && std::path::Path::new(dir).is_dir());
    Ok(Some(util::shell_command(cwd, &argv)))
}

fn describe(state: &WinState) -> String {
    state
        .app_id
        .clone()
        .or_else(|| state.title.clone())
        .unwrap_or_else(|| "<unknown>".to_string())
}

fn sort_key(state: &WinState) -> (String, u8, usize, usize) {
    let workspace = match &state.workspace {
        WsRef::Name { name, output } => format!(
            "0:{}:{}",
            name,
            output.as_deref().unwrap_or_default()
        ),
        WsRef::Index { idx, output } => format!(
            "1:{idx}:{}",
            output.as_deref().unwrap_or_default()
        ),
    };
    match state.placement {
        Placement::Tiled { col, tile, .. } => (workspace, 0, col, tile),
        Placement::Floating { x, y, .. } => {
            (workspace, 1, x.max(0.0) as usize, y.max(0.0) as usize)
        }
    }
}

fn workspace_reference(ws: &WsRef) -> WorkspaceReferenceArg {
    match ws {
        WsRef::Name { name, .. } => WorkspaceReferenceArg::Name(name.clone()),
        WsRef::Index { idx, .. } => WorkspaceReferenceArg::Index(*idx),
    }
}

fn target_output<'a>(ws: &WsRef, out_map: &'a OutputMap) -> Target<'a> {
    let name = match ws {
        WsRef::Name { output, .. } => output.as_deref(),
        WsRef::Index { output, .. } => output.as_deref(),
    };
    let Some(name) = name else {
        return Target::Any;
    };
    match out_map.targets.get(name) {
        Some(Some(mapped)) => Target::Mapped(mapped),
        _ => Target::Unavailable(name.to_string()),
    }
}

fn build_output_map(saved: &[OutputInfo], current: &HashMap<String, Output>) -> OutputMap {
    let mut targets: HashMap<String, Option<MappedOutput>> = saved
        .iter()
        .map(|info| (info.name.clone(), None))
        .collect();
    let mut used: HashSet<String> = HashSet::new();

    // Exact connector names win first, but only when the identity does not contradict them.
    for info in saved {
        if let Some(output) = current.get(&info.name) {
            if output_identity_matches(info, output) {
                targets.insert(info.name.clone(), Some(mapped_output(info, output)));
                used.insert(output.name.clone());
            }
        }
    }

    // Otherwise a renamed connector needs a mutually unique identity match. Count how
    // many unresolved saved outputs can use each remaining connector; assign only when
    // both sides have exactly one candidate. Never fall back to snapshot order.
    let unresolved: Vec<&OutputInfo> = saved
        .iter()
        .filter(|info| {
            targets
                .get(&info.name)
                .and_then(|target| target.as_ref())
                .is_none()
        })
        .collect();
    let mut candidates: Vec<(&OutputInfo, Vec<&Output>)> = Vec::new();
    let mut current_usage: HashMap<String, usize> = HashMap::new();
    for info in unresolved {
        let available: Vec<&Output> = current
            .values()
            .filter(|output| {
                !used.contains(&output.name) && output_identity_matches(info, output)
            })
            .collect();
        for output in &available {
            *current_usage.entry(output.name.clone()).or_default() += 1;
        }
        candidates.push((info, available));
    }
    for (info, available) in candidates {
        if available.len() == 1 && current_usage.get(&available[0].name).copied() == Some(1) {
            targets.insert(
                info.name.clone(),
                Some(mapped_output(info, available[0])),
            );
        }
    }

    OutputMap { targets }
}

fn output_identity_matches(saved: &OutputInfo, current: &Output) -> bool {
    current.logical.is_some() && output_matches(saved, current)
}

fn mapped_output(saved: &OutputInfo, current: &Output) -> MappedOutput {
    let (width, height) = current
        .logical
        .as_ref()
        .map(|logical| (logical.width, logical.height))
        .unwrap_or((0, 0));
    MappedOutput {
        name: current.name.clone(),
        width,
        height,
        saved_width: saved.width,
        saved_height: saved.height,
    }
}

fn workspace_outputs(workspaces: &[Workspace]) -> HashMap<u64, String> {
    workspaces
        .iter()
        .filter_map(|ws| ws.output.clone().map(|output| (ws.id, output)))
        .collect()
}

fn window_workspace(niri: &mut Niri, id: u64) -> Result<Option<u64>> {
    Ok(niri
        .windows()?
        .into_iter()
        .find(|w| w.id == id)
        .and_then(|w| w.workspace_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use niri_ipc::{LogicalOutput, Output as NiriOutput, Transform, Window, WindowLayout};

    fn output_info(name: &str, serial: Option<&str>) -> OutputInfo {
        OutputInfo {
            name: name.to_string(),
            make: "Fake".to_string(),
            model: "Same".to_string(),
            serial: serial.map(str::to_string),
            width: 1920,
            height: 1080,
        }
    }

    fn current_output(name: &str, serial: Option<&str>) -> NiriOutput {
        NiriOutput {
            name: name.to_string(),
            make: "Fake".to_string(),
            model: "Same".to_string(),
            serial: serial.map(str::to_string),
            physical_size: None,
            modes: Vec::new(),
            current_mode: None,
            is_custom_mode: false,
            vrr_supported: false,
            vrr_enabled: false,
            logical: Some(LogicalOutput {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                scale: 1.0,
                transform: Transform::Normal,
            }),
        }
    }

    fn mapped_name(map: &OutputMap, saved: &str) -> Option<String> {
        map.targets
            .get(saved)
            .and_then(|target| target.as_ref())
            .map(|mapped| mapped.name.clone())
    }

    fn window(id: u64, app: Option<&str>, title: &str) -> Window {
        Window {
            id,
            title: Some(title.to_string()),
            app_id: app.map(str::to_string),
            pid: None,
            workspace_id: Some(1),
            is_focused: false,
            is_floating: false,
            is_urgent: false,
            layout: WindowLayout {
                pos_in_scrolling_layout: Some((1, 1)),
                tile_size: (800.0, 600.0),
                window_size: (800, 600),
                tile_pos_in_workspace_view: Some((0.0, 0.0)),
                window_offset_in_tile: (0.0, 0.0),
            },
            focus_timestamp: None,
        }
    }

    fn saved(app: Option<&str>, title: &str) -> WinState {
        WinState {
            app_id: app.map(str::to_string),
            title: Some(title.to_string()),
            cmdline: Vec::new(),
            cwd: None,
            workspace: WsRef::Name {
                name: "main".to_string(),
                output: None,
            },
            placement: Placement::Tiled {
                col: 1,
                tile: 1,
                width: 800,
                height: 600,
            },
            focused: true,
        }
    }

    #[test]
    fn no_app_id_duplicate_title_is_ambiguous() {
        let windows = [window(1, Some("a"), "same"), window(2, Some("b"), "same")];
        let pick = pick_existing(&windows, &HashSet::new(), &saved(None, "same"), false, &HashSet::new());
        assert!(matches!(pick, Pick::Ambiguous));
    }

    #[test]
    fn no_app_id_unique_title_matches() {
        let windows = [window(1, Some("a"), "unique")];
        let pick = pick_existing(&windows, &HashSet::new(), &saved(None, "unique"), false, &HashSet::new());
        assert!(matches!(pick, Pick::Match(1)));
    }

    #[test]
    fn title_fallback_ignores_initial_windows() {
        let windows = [
            window(1, Some("old"), "term"),
            window(2, Some("new"), "term"),
        ];
        let initial: HashSet<u64> = [1].into_iter().collect();
        let pick = pick_existing(
            &windows,
            &HashSet::new(),
            &saved(Some("saved"), "term"),
            true,
            &initial,
        );
        assert!(matches!(pick, Pick::Match(2)));
    }

    #[test]
    fn title_fallback_requires_one_new_window() {
        let windows = [
            window(2, Some("new-a"), "term"),
            window(3, Some("new-b"), "term"),
        ];
        let pick = pick_existing(
            &windows,
            &HashSet::new(),
            &saved(Some("saved"), "term"),
            true,
            &HashSet::new(),
        );
        assert!(matches!(pick, Pick::Ambiguous));
    }

    #[test]
    fn no_app_id_late_match_ignores_initial_window() {
        let windows = [
            window(1, Some("old"), "term"),
            window(2, Some("new"), "term"),
        ];
        let initial: HashSet<u64> = [1].into_iter().collect();
        let pick = pick_existing(
            &windows,
            &HashSet::new(),
            &saved(None, "term"),
            true,
            &initial,
        );
        assert!(matches!(pick, Pick::Match(2)));
    }

    #[test]
    fn same_app_id_duplicate_title_is_ambiguous() {
        let windows = [
            window(1, Some("app"), "same"),
            window(2, Some("app"), "same"),
        ];
        let pick = pick_existing(
            &windows,
            &HashSet::new(),
            &saved(Some("app"), "same"),
            false,
            &HashSet::new(),
        );
        assert!(matches!(pick, Pick::Ambiguous));
    }

    #[test]
    fn same_app_id_unique_title_matches() {
        let windows = [
            window(1, Some("app"), "same"),
            window(2, Some("app"), "other"),
        ];
        let pick = pick_existing(
            &windows,
            &HashSet::new(),
            &saved(Some("app"), "same"),
            false,
            &HashSet::new(),
        );
        assert!(matches!(pick, Pick::Match(1)));
    }

    fn output_map(
        saved: Vec<OutputInfo>,
        current: Vec<NiriOutput>,
    ) -> OutputMap {
        let current: HashMap<String, NiriOutput> = current
            .into_iter()
            .map(|output| (output.name.clone(), output))
            .collect();
        build_output_map(&saved, &current)
    }

    #[test]
    fn exact_connector_wins_when_identity_matches() {
        let map = output_map(
            vec![output_info("DP-1", None)],
            vec![
                current_output("DP-1", None),
                current_output("DP-2", None),
            ],
        );
        assert_eq!(mapped_name(&map, "DP-1").as_deref(), Some("DP-1"));
    }

    #[test]
    fn unique_model_renames_single_output() {
        let map = output_map(
            vec![output_info("eDP-1", None)],
            vec![current_output("DP-2", None)],
        );
        assert_eq!(mapped_name(&map, "eDP-1").as_deref(), Some("DP-2"));
    }

    #[test]
    fn unique_serial_renames_output() {
        let map = output_map(
            vec![output_info("eDP-1", Some("SERIAL-1"))],
            vec![current_output("DP-3", Some("SERIAL-1"))],
        );
        assert_eq!(mapped_name(&map, "eDP-1").as_deref(), Some("DP-3"));
    }

    #[test]
    fn serial_identity_survives_model_string_change() {
        let mut current = current_output("DP-3", Some("SERIAL-1"));
        current.model = "Changed".to_string();
        let map = output_map(vec![output_info("eDP-1", Some("SERIAL-1"))], vec![current]);
        assert_eq!(mapped_name(&map, "eDP-1").as_deref(), Some("DP-3"));
    }

    #[test]
    fn two_identical_outputs_without_serial_are_unresolved() {
        let map = output_map(
            vec![output_info("A", None), output_info("B", None)],
            vec![current_output("C", None), current_output("D", None)],
        );
        assert!(mapped_name(&map, "A").is_none());
        assert!(mapped_name(&map, "B").is_none());
    }

    #[test]
    fn contradicting_exact_connector_is_not_used() {
        let map = output_map(
            vec![output_info("DP-1", Some("A"))],
            vec![
                current_output("DP-1", Some("B")),
                current_output("DP-2", Some("A")),
            ],
        );
        assert_eq!(mapped_name(&map, "DP-1").as_deref(), Some("DP-2"));
    }

    #[test]
    fn two_saved_identical_outputs_one_current_stay_unresolved() {
        let map = output_map(
            vec![output_info("A", None), output_info("B", None)],
            vec![current_output("C", None)],
        );
        assert!(mapped_name(&map, "A").is_none());
        assert!(mapped_name(&map, "B").is_none());
    }

    #[test]
    fn mixed_serial_overlap_stays_unresolved_in_both_orders() {
        for saved in [
            vec![output_info("A", Some("S")), output_info("B", None)],
            vec![output_info("B", None), output_info("A", Some("S"))],
        ] {
            let map = output_map(saved, vec![current_output("C", Some("S"))]);
            assert!(mapped_name(&map, "A").is_none());
            assert!(mapped_name(&map, "B").is_none());
        }
    }

    #[test]
    fn duplicate_app_with_different_title_is_ambiguous() {
        let windows = [window(68, Some("kitty"), "herdr")];
        let pick = pick_existing_with(
            &windows,
            &HashSet::new(),
            &saved(Some("kitty"), "term"),
            false,
            &HashSet::new(),
            true,
        );
        assert!(matches!(pick, Pick::Ambiguous));
    }

    #[test]
    fn duplicate_app_with_matching_title_still_matches() {
        let windows = [window(7, Some("kitty"), "term")];
        let pick = pick_existing_with(
            &windows,
            &HashSet::new(),
            &saved(Some("kitty"), "term"),
            false,
            &HashSet::new(),
            true,
        );
        assert!(matches!(pick, Pick::Match(7)));
    }
}

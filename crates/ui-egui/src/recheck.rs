//! Preview-only raws rechecked when a library opens (issue #662): a raw imported while its format
//! couldn't be decoded is probed again when the library opens in another LightCraft version (see
//! `lightcraft_engine::cmd::recheck`). The probe runs on a worker thread, so opening never waits
//! for it; the result is applied back here, unless another library was opened meanwhile.

use lightcraft_engine::cmd::recheck;

use crate::LightcraftApp;

/// The activity stack's label while the files are read.
pub const LABEL: &str = "Checking raw files";

/// Once per opened library, and when browsed photos were added to it (called every frame): start the recheck when it
/// has stale photos.
pub fn tick(app: &mut LightcraftApp) {
    let library = app.session.library_generation();
    // (added while files are being read: once that is done)
    let added = app.session.added_unread && !app.tasks.is_running(LABEL);
    if !added && app.ui.rechecked_library == Some(library) {
        return;
    }
    app.session.added_unread = false;
    app.ui.rechecked_library = Some(library);
    start(app, |s| recheck::stale(s, false));
}

/// Use the same offline preview safeguards when revisiting a Local folder.
pub fn browsed(app: &mut LightcraftApp, files: &[String]) {
    start(app, |s| recheck::browsed_orfs(s, files));
}

/// How many files one background task reads. What it learnt is applied before the next one starts, so closing the app
/// loses little of a long list (a network folder added to the library after browsing it).
pub(crate) const BATCH: usize = 64;

/// What the batches so far found, for the message at the end.
#[derive(Default)]
struct Found {
    cleared: usize,
    deferred: bool,
}

fn start(app: &mut LightcraftApp, plan: impl FnOnce(&mut lightcraft_engine::Session) -> Vec<recheck::Stale>) {
    if recheck::file_probe(&app.session).is_some() {
        let stale = plan(&mut app.session);
        read(app, stale, Found::default());
    }
}

/// Read the files of the first [`BATCH`] of `stale`, apply what they say, and go on with the rest.
fn read(app: &mut LightcraftApp, mut stale: Vec<recheck::Stale>, mut found: Found) {
    let Some(probe) = recheck::file_probe(&app.session) else { return };
    if stale.is_empty() {
        return;
    }
    let library = app.session.library_generation();
    let rest = stale.split_off(stale.len().min(BATCH));
    let work = recheck::probe_job(&mut app.session, probe, stale);
    let done = move |app: &mut LightcraftApp, ctx: &egui::Context, checked: recheck::Checked| {
        if app.session.library_generation() != library {
            return;
        }
        found.deferred |= !checked.deferred.is_empty();
        match recheck::apply(&mut app.session, checked.results) {
            Ok(r) => found.cleared = found.cleared.saturating_add(r.cleared.len()),
            Err(e) => {
                log::warn!("recheck of preview-only raws: {e}");
                return;
            }
        }
        if rest.is_empty() { report(app, ctx, &found) } else { read(app, rest, found) }
    };
    if let Err(e) = crate::tasks::spawn(app, LABEL, Some("recheck"), work, done) {
        log::warn!("{e}");
    }
}

fn report(app: &mut LightcraftApp, ctx: &egui::Context, found: &Found) {
    let mut message = match found.cleared {
        0 => String::new(),
        1 => crate::i18n::tr("1 raw can now be developed from its raw data").to_owned(),
        n => crate::i18n::tr_format!("{n} raws can now be developed from their raw data", n = n),
    };
    if found.deferred {
        if !message.is_empty() {
            message.push('\n');
        }
        message.push_str(crate::i18n::tr(
                        "Some ORF photos still use their previous Smart Previews. Check that the Smart Previews folder is connected and writable, then recheck the photos.",
                    ));
        app.toast_error(ctx, message);
    } else if !message.is_empty() {
        app.toast(ctx, message);
    }
}

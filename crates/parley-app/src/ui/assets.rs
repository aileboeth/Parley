//! Embedded UI assets: lobe-icons brand marks (MIT) and Lucide line icons (ISC).

use std::borrow::Cow;

use gpui::{AssetSource, SharedString};

macro_rules! embedded {
    ($($path:literal),* $(,)?) => {
        &[$(($path, include_bytes!(concat!("../../assets/", $path)) as &[u8])),*]
    };
}

static FILES: &[(&str, &[u8])] = embedded![
    "brands/antigravity.svg",
    "brands/claude.svg",
    "brands/codex.svg",
    "brands/parley.svg",
    "icons/alert.svg",
    "icons/archive.svg",
    "icons/arrow-down.svg",
    "icons/at-sign.svg",
    "icons/bot.svg",
    "icons/chevron-left.svg",
    "icons/external.svg",
    "icons/brain.svg",
    "icons/check.svg",
    "icons/chevron-down.svg",
    "icons/chevron-right.svg",
    "icons/chev-updown.svg",
    "icons/copy.svg",
    "icons/eye.svg",
    "icons/gauge.svg",
    "icons/file.svg",
    "icons/flask.svg",
    "icons/folder-plus.svg",
    "icons/git-branch.svg",
    "icons/git-merge.svg",
    "icons/image.svg",
    "icons/jobs.svg",
    "icons/list.svg",
    "icons/lock.svg",
    "icons/log-in.svg",
    "icons/message.svg",
    "icons/messages.svg",
    "icons/minus.svg",
    "icons/more.svg",
    "icons/package.svg",
    "icons/pencil.svg",
    "icons/plus.svg",
    "icons/refresh.svg",
    "icons/repeat.svg",
    "icons/rotate-ccw.svg",
    "icons/search.svg",
    "icons/send.svg",
    "icons/settings.svg",
    "icons/shield.svg",
    "icons/sliders.svg",
    "icons/square.svg",
    "icons/term.svg",
    "icons/terminal.svg",
    "icons/trash.svg",
    "icons/unlock.svg",
    "icons/user.svg",
    "icons/users.svg",
    "icons/wrench.svg",
    "icons/arrow-up.svg",
    "icons/diff.svg",
    "icons/folder.svg",
    "icons/keyboard.svg",
    "icons/panel-left.svg",
    "icons/panel-right.svg",
    "icons/pin.svg",
    "icons/square-pen.svg",
    "icons/win-close.svg",
    "icons/win-max.svg",
    "icons/win-min.svg",
    "icons/win-restore.svg",
    "icons/x.svg",
    "motion/disc.svg",
    "motion/ring.svg",
    "status/blocked.svg",
    "status/cancelled.svg",
    "status/consult.svg",
    "status/failed.svg",
    "status/merged.svg",
    "status/ok.svg",
    "status/queued.svg",
    "status/review.svg",
    "status/running.svg",
    "status/stop.svg",
    "status-warm/blocked.svg",
    "status-warm/cancelled.svg",
    "status-warm/consult.svg",
    "status-warm/failed.svg",
    "status-warm/merged.svg",
    "status-warm/ok.svg",
    "status-warm/queued.svg",
    "status-warm/review.svg",
    "status-warm/running.svg",
    "status-warm/stop.svg",
];

pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> anyhow::Result<Option<Cow<'static, [u8]>>> {
        Ok(FILES
            .iter()
            .find(|(p, _)| *p == path)
            .map(|(_, bytes)| Cow::Borrowed(*bytes)))
    }

    fn list(&self, path: &str) -> anyhow::Result<Vec<SharedString>> {
        Ok(FILES
            .iter()
            .filter(|(p, _)| p.starts_with(path))
            .map(|(p, _)| SharedString::from(*p))
            .collect())
    }
}

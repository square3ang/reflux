//! `EmbedGifv`: a GIF link's video plays muted and looping in place of its still, while its
//! tile is on screen and GIFs autoplay (else while hovered).

use std::cell::RefCell;
use std::collections::HashMap;
use std::time::{Duration, Instant};

use rune::{El, Player, PlayerState, SurfaceFit, el};

use super::ShellState;

/// Players at once; more on screen show their stills.
const MAX: usize = 6;
/// A tile not drawn for this long stops its player.
const LINGER: Duration = Duration::from_secs(2);

#[derive(Default)]
pub struct Gifv {
    clips: HashMap<String, Player>,
    /// Tiles drawn by the view, with their video URL and when they were last drawn.
    seen: RefCell<HashMap<String, (String, Instant)>>,
}

/// From the view: `key` wants `url` playing. Returns the playing video at `size` once its
/// first frame arrived (the still shows until then).
pub fn want(st: &ShellState, key: &str, url: &str, size: (f32, f32)) -> Option<El> {
    st.media_ui.gifv.seen.borrow_mut().insert(key.to_string(), (url.to_string(), Instant::now()));
    let player = st.media_ui.gifv.clips.get(key)?;
    (player.state() == PlayerState::Playing && player.natural_size().is_some())
        .then(|| el().size(size.0, size.1).video(player, SurfaceFit::Fill))
}

/// Once a frame: start newly visible players and release those that have left the viewport.
pub fn poll(st: &mut ShellState, tx: &mut rune::Tx) -> bool {
    let g = &mut st.media_ui.gifv;
    let now = Instant::now();
    let seen: Vec<(String, String)> = {
        let mut s = g.seen.borrow_mut();
        s.retain(|_, (_, at)| now.duration_since(*at) < LINGER);
        s.iter().map(|(k, (u, _))| (k.clone(), u.clone())).collect()
    };
    let before = g.clips.len();
    g.clips.retain(|k, _| seen.iter().any(|(s, _)| s == k));
    let mut changed = g.clips.len() != before;
    for (k, url) in seen {
        if g.clips.len() >= MAX || g.clips.contains_key(&k) {
            continue;
        }
        let player = Player::url(url);
        player.set_muted(true);
        player.set_looping(true);
        player.play();
        g.clips.insert(k, player);
    }
    if !g.clips.is_empty() {
        // Redraw so tiles keep reporting themselves (and dropped ones stop).
        tx.wake_after(Duration::from_millis(500));
        changed = true;
    }
    changed
}

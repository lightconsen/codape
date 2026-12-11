//! Chords and their tracking: a binding written as several keystrokes in
//! order, the timeout that bounds the pause between them, and the tracker
//! that resolves a pending prefix against the next key.

use crossterm::event::KeyEvent;

use super::{Action, Context, KeyBindings, KeyStroke, StrokeCode};

/// How long a chord may pause between its keystrokes.
///
/// Long enough that a deliberate two-key sequence fits inside it, short enough
/// that a key which is also the start of a chord does not feel stuck.
pub const CHORD_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1500);

/// One binding as written: a single keystroke, or several pressed in order.
///
/// Chords exist because modifiers run out. `ctrl+x` alone hands the prompt to
/// an editor; `ctrl+x ctrl+e` is the shape an editor-driven agent's users
/// expect, and it needs a sequence rather than a wider modifier set no
/// terminal reliably reports.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Chord {
    strokes: Vec<KeyStroke>,
}

impl Chord {
    /// Parse a binding such as `ctrl+o`, `esc`, or `ctrl+x ctrl+e`.
    ///
    /// # Errors
    ///
    /// Returns a description of what was wrong, suitable for a validation
    /// note.
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut strokes = Vec::new();
        for part in text.split_whitespace() {
            strokes.push(KeyStroke::parse(part)?);
        }
        if strokes.is_empty() {
            return Err("empty keystroke".into());
        }
        Ok(Self { strokes })
    }

    /// A chord of the one keystroke.
    #[must_use]
    pub fn single(stroke: KeyStroke) -> Self {
        Self {
            strokes: vec![stroke],
        }
    }

    /// The keystrokes, in the order they are pressed.
    #[must_use]
    pub fn strokes(&self) -> &[KeyStroke] {
        &self.strokes
    }

    /// How many keystrokes the chord has.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.strokes.len()
    }

    /// Whether the chord has no keystrokes. Never true for a parsed chord;
    /// present because a `len()` without it is a clippy lint.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.strokes.is_empty()
    }

    /// The canonical spelling: the keystrokes joined by a space.
    #[must_use]
    pub fn display(&self) -> String {
        self.strokes
            .iter()
            .map(KeyStroke::display)
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Whether two keystrokes mean the same key, as a terminal reports them.
///
/// The same folding [`KeyStroke::matches`] applies: `A` and `a` with SHIFT are
/// one key, and so are `space` and the space character. A chord compares
/// keystroke values rather than events, so this is the equality it uses.
pub(super) fn strokes_agree(a: &KeyStroke, b: &KeyStroke) -> bool {
    if a.ctrl != b.ctrl || a.alt != b.alt || a.shift != b.shift {
        return false;
    }
    match (a.code, b.code) {
        (StrokeCode::Char(left), StrokeCode::Char(right)) => left.eq_ignore_ascii_case(&right),
        (left, right) => left == right,
    }
}

/// What a keystroke means, given the strokes of a chord already pressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SequenceResolution {
    /// The sequence is a binding.
    Action(Action),
    /// The sequence so far starts a binding that needs more keystrokes.
    Pending,
    /// Nothing is bound to the sequence.
    None,
}

/// What one key press did to the chord being typed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChordStep {
    /// The key is not part of a chord; handle it as itself.
    Pass,
    /// The key extended a chord; more keystrokes are needed.
    Pending,
    /// The key completed a chord.
    Complete(Action),
}

/// The keystrokes of a chord pressed so far.
///
/// The REPL feeds every key through this before doing anything else, so a
/// chord's first strokes are held instead of acted on. A single-keystroke
/// binding is unaffected: nothing is pending and the key starts no chord, so
/// the press passes straight through.
#[derive(Debug, Clone, Default)]
pub struct ChordTracker {
    pending: Vec<KeyStroke>,
    /// The event that most recently extended the sequence. Kept so a timeout
    /// can replay it as what it means on its own.
    last: Option<KeyEvent>,
    /// The next press replays `last` and must not start a chord again.
    replay: bool,
}

impl ChordTracker {
    /// The keystrokes held so far, for display.
    #[must_use]
    pub fn pending(&self) -> &[KeyStroke] {
        &self.pending
    }

    /// Whether a sequence is being held.
    #[must_use]
    pub const fn is_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Feed one key press in.
    pub fn press(
        &mut self,
        bindings: &KeyBindings,
        context: Context,
        event: &KeyEvent,
    ) -> ChordStep {
        if self.replay {
            self.replay = false;
            return ChordStep::Pass;
        }
        let stroke = KeyStroke::from_event(event);
        // A key that both stands alone and starts a longer chord waits: the
        // longer chord could never be typed otherwise. The timeout replays it
        // as the binding it has by itself.
        let extends = bindings.extends_to_longer(context, &self.pending, &stroke);
        match bindings.resolve_sequence(context, &self.pending, &stroke) {
            SequenceResolution::Action(action) if !extends => {
                self.pending.clear();
                self.last = None;
                ChordStep::Complete(action)
            }
            SequenceResolution::Action(_) | SequenceResolution::Pending => {
                self.pending.push(stroke);
                self.last = Some(*event);
                ChordStep::Pending
            }
            // An unrelated key abandons the sequence and is handled as
            // itself; the held strokes are lost, the way a Vim prefix is lost
            // when the next key cannot follow it.
            SequenceResolution::None => {
                self.pending.clear();
                self.last = None;
                ChordStep::Pass
            }
        }
    }

    /// Drop the held sequence, returning the key to replay.
    ///
    /// Only a one-keystroke prefix is replayed: `ctrl+x` both opens the editor
    /// and starts `ctrl+x ctrl+e`, so when the second keystroke does not
    /// arrive the first has to mean what it means alone. Replaying the second
    /// stroke of a longer partial chord would be worse than dropping it — it
    /// would fire a binding the person never asked for.
    ///
    /// The caller handles the returned event as an ordinary key press, not
    /// through [`Self::press`]: the sequence is already over.
    pub fn expire(&mut self) -> Option<KeyEvent> {
        let single = self.pending.len() == 1;
        let last = self.last.take();
        self.pending.clear();
        if single {
            // The next press is the replay and must not be held again; it
            // would otherwise start the same chord a second time.
            self.replay = last.is_some();
            last
        } else {
            None
        }
    }

    /// Forget the sequence without replaying anything.
    pub fn clear(&mut self) {
        self.pending.clear();
        self.last = None;
        self.replay = false;
    }
}

pub(super) const fn is_ctrl(modifier: &str) -> bool {
    modifier.eq_ignore_ascii_case("ctrl") || modifier.eq_ignore_ascii_case("control")
}

pub(super) fn is_alt(modifier: &str) -> bool {
    ["alt", "opt", "option", "meta"]
        .iter()
        .any(|name| modifier.eq_ignore_ascii_case(name))
}

pub(super) fn is_cmd(modifier: &str) -> bool {
    ["cmd", "command", "super", "win"]
        .iter()
        .any(|name| modifier.eq_ignore_ascii_case(name))
}

/// Whether a chord's first `pending.len() + 1` strokes are `pending` then
/// `stroke`.
///
/// `None` when they are not: a chord the sequence has already diverged from.
/// `Some(n)` gives how many strokes matched, so the caller can tell a complete
/// binding from a prefix of a longer one.
pub(super) fn sequence_prefix_len(
    chord: &[KeyStroke],
    pending: &[KeyStroke],
    stroke: &KeyStroke,
) -> Option<usize> {
    let wanted = pending.len() + 1;
    if chord.len() < wanted {
        return None;
    }
    let combined = pending.iter().chain(std::iter::once(stroke));
    if chord
        .iter()
        .zip(combined)
        .all(|(bound, pressed)| strokes_agree(bound, pressed))
    {
        Some(wanted)
    } else {
        None
    }
}

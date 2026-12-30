//! Format-agnostic MIDI event type shared by every backend.

/// A MIDI event positioned inside an audio block.
///
/// `offset` is the sample offset inside the block (`0..num_samples`). Velocities and pressures are
/// normalized to `0.0..=1.0`; pitch bend values use the MIDI 1.0 range `0..=16383` (center 8192).
/// Backends convert to and from their native representation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MidiEvent {
    NoteOn {
        offset: u32,
        channel: u8,
        key: u8,
        velocity: f32,
        note_id: Option<i32>,
    },
    NoteOff {
        offset: u32,
        channel: u8,
        key: u8,
        velocity: f32,
        note_id: Option<i32>,
    },
    PolyPressure {
        offset: u32,
        channel: u8,
        key: u8,
        pressure: f32,
        note_id: Option<i32>,
    },
    ControlChange {
        offset: u32,
        channel: u8,
        controller: u8,
        value: u8,
    },
    PitchBend {
        offset: u32,
        channel: u8,
        value: u16,
    },
    ChannelPressure {
        offset: u32,
        channel: u8,
        pressure: f32,
    },
    ProgramChange {
        offset: u32,
        channel: u8,
        program: u8,
    },
}

impl MidiEvent {
    /// Sample offset of the event inside the current block.
    pub fn offset(&self) -> u32 {
        match *self {
            MidiEvent::NoteOn { offset, .. }
            | MidiEvent::NoteOff { offset, .. }
            | MidiEvent::PolyPressure { offset, .. }
            | MidiEvent::ControlChange { offset, .. }
            | MidiEvent::PitchBend { offset, .. }
            | MidiEvent::ChannelPressure { offset, .. }
            | MidiEvent::ProgramChange { offset, .. } => offset,
        }
    }

    /// MIDI channel of the event (`0..=15`; user interfaces display channel + 1).
    pub fn channel(&self) -> u8 {
        match *self {
            MidiEvent::NoteOn { channel, .. }
            | MidiEvent::NoteOff { channel, .. }
            | MidiEvent::PolyPressure { channel, .. }
            | MidiEvent::ControlChange { channel, .. }
            | MidiEvent::PitchBend { channel, .. }
            | MidiEvent::ChannelPressure { channel, .. }
            | MidiEvent::ProgramChange { channel, .. } => channel,
        }
    }

    /// Returns the same event with its offset clamped to `0..=max_offset`.
    pub fn clamped_offset(mut self, max_offset: u32) -> Self {
        let offset = self.offset().min(max_offset);
        match &mut self {
            MidiEvent::NoteOn { offset: slot, .. }
            | MidiEvent::NoteOff { offset: slot, .. }
            | MidiEvent::PolyPressure { offset: slot, .. }
            | MidiEvent::ControlChange { offset: slot, .. }
            | MidiEvent::PitchBend { offset: slot, .. }
            | MidiEvent::ChannelPressure { offset: slot, .. }
            | MidiEvent::ProgramChange { offset: slot, .. } => *slot = offset,
        }
        self
    }

    /// Returns the same event on another MIDI channel (`0..=15`).
    pub fn with_channel(mut self, new_channel: u8) -> Self {
        let new_channel = new_channel & 0x0F;
        match &mut self {
            MidiEvent::NoteOn { channel, .. }
            | MidiEvent::NoteOff { channel, .. }
            | MidiEvent::PolyPressure { channel, .. }
            | MidiEvent::ControlChange { channel, .. }
            | MidiEvent::PitchBend { channel, .. }
            | MidiEvent::ChannelPressure { channel, .. }
            | MidiEvent::ProgramChange { channel, .. } => *channel = new_channel,
        }
        self
    }

    /// Returns the same event shifted in time by `delta` samples (saturating).
    pub fn with_offset(mut self, new_offset: u32) -> Self {
        match &mut self {
            MidiEvent::NoteOn { offset, .. }
            | MidiEvent::NoteOff { offset, .. }
            | MidiEvent::PolyPressure { offset, .. }
            | MidiEvent::ControlChange { offset, .. }
            | MidiEvent::PitchBend { offset, .. }
            | MidiEvent::ChannelPressure { offset, .. }
            | MidiEvent::ProgramChange { offset, .. } => *offset = new_offset,
        }
        self
    }

    /// Key (note number) of a note-bearing event, or `None` for channel messages without a key.
    pub fn key(&self) -> Option<u8> {
        match *self {
            MidiEvent::NoteOn { key, .. }
            | MidiEvent::NoteOff { key, .. }
            | MidiEvent::PolyPressure { key, .. } => Some(key),
            _ => None,
        }
    }

    /// Returns the same event with its note key replaced (no-op for events without a key).
    pub fn with_key(mut self, new_key: u8) -> Self {
        let new_key = new_key & 0x7F;
        match &mut self {
            MidiEvent::NoteOn { key, .. }
            | MidiEvent::NoteOff { key, .. }
            | MidiEvent::PolyPressure { key, .. } => *key = new_key,
            _ => {}
        }
        self
    }

    /// Returns `true` when this event is a note-on (velocity > 0) or a note-off.
    pub fn is_note_on_or_off(&self) -> bool {
        matches!(self, MidiEvent::NoteOn { .. } | MidiEvent::NoteOff { .. })
    }

    /// Whether this event releases notes (NoteOff, CC 120 All Sound Off, CC 123 All Notes Off).
    pub fn is_note_release(&self) -> bool {
        matches!(
            self,
            MidiEvent::NoteOff { .. }
                | MidiEvent::ControlChange {
                    controller: 120 | 123,
                    ..
                }
        )
    }

    /// Builds a `NoteOff` event for `channel`/`key` at `offset`.
    pub fn note_off(offset: u32, channel: u8, key: u8) -> Self {
        MidiEvent::NoteOff {
            offset,
            channel: channel & 0x0F,
            key: key & 0x7F,
            velocity: 0.0,
            note_id: None,
        }
    }
}

/// Appends one MIDI event to a preallocated per-block buffer without ever allocating.
///
/// The buffer is bounded by `min(capacity, destination.capacity())`. When it is full, a note
/// release (NoteOff, CC 120 All Sound Off, CC 123 All Notes Off) is never dropped: it replaces
/// an already queued NoteOn (preferring the same channel/key) so that a saturated block cannot
/// leave a note stuck on a downstream synth. Any other event is dropped when the buffer is full.
/// Returns `true` when the event was stored.
pub fn push_midi_event_bounded(
    destination: &mut Vec<MidiEvent>,
    event: MidiEvent,
    capacity: usize,
) -> bool {
    let limit = capacity.min(destination.capacity());
    if destination.len() < limit {
        destination.push(event);
        return true;
    }
    if !event.is_note_release() {
        return false;
    }
    let same_note = destination.iter().position(|stored| {
        matches!(
            stored,
            MidiEvent::NoteOn { channel, key, .. }
                if *channel == event.channel() && Some(*key) == event.key()
        )
    });
    let any_note = destination
        .iter()
        .position(|stored| matches!(stored, MidiEvent::NoteOn { .. }));
    let index = same_note
        .or(any_note)
        // No queued NoteOn can be cancelled (for example the buffer is full of CC events, or
        // the note was started in an earlier block): replace a non-release event instead of
        // dropping the release and leaving a downstream synth with a stuck note.
        .or_else(|| destination.iter().position(|stored| !stored.is_note_release()));
    let Some(index) = index else {
        return false;
    };
    destination.remove(index);
    destination.push(event);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note_on(offset: u32, key: u8) -> MidiEvent {
        MidiEvent::NoteOn {
            offset,
            channel: 0,
            key,
            velocity: 0.8,
            note_id: None,
        }
    }

    #[test]
    fn bounded_push_keeps_note_releases_when_full() {
        let mut buffer = Vec::with_capacity(4);
        for key in 0..4u8 {
            assert!(push_midi_event_bounded(&mut buffer, note_on(key as u32, key), 4));
        }
        assert_eq!(buffer.len(), 4);
        // A new NoteOn is dropped when the buffer is full.
        assert!(!push_midi_event_bounded(&mut buffer, note_on(0, 9), 4));
        // A NoteOff is never lost: it replaces the NoteOn of the same note.
        assert!(push_midi_event_bounded(&mut buffer, MidiEvent::note_off(1, 0, 2), 4));
        assert!(buffer
            .iter()
            .any(|event| matches!(event, MidiEvent::NoteOff { key: 2, .. })));
        assert!(!buffer
            .iter()
            .any(|event| matches!(event, MidiEvent::NoteOn { key: 2, .. })));
        // CC 123 replaces any remaining NoteOn.
        let all_notes_off = MidiEvent::ControlChange {
            offset: 2,
            channel: 0,
            controller: 123,
            value: 0,
        };
        assert!(push_midi_event_bounded(&mut buffer, all_notes_off, 4));
        assert_eq!(
            buffer
                .iter()
                .filter(|event| matches!(event, MidiEvent::NoteOn { .. }))
                .count(),
            2
        );
        // A buffer without spare capacity never allocates (audio-thread safety).
        let mut empty = Vec::new();
        assert!(!push_midi_event_bounded(&mut empty, note_on(0, 1), 4));
        assert_eq!(empty.capacity(), 0);
    }

    #[test]
    fn bounded_push_keeps_release_when_no_note_on_is_queued() {
        let cc = |controller: u8| MidiEvent::ControlChange {
            offset: 0,
            channel: 0,
            controller,
            value: 1,
        };
        let mut buffer = Vec::with_capacity(2);
        assert!(push_midi_event_bounded(&mut buffer, cc(1), 2));
        assert!(push_midi_event_bounded(&mut buffer, cc(2), 2));
        assert!(!push_midi_event_bounded(&mut buffer, cc(3), 2));
        // The note was started in an earlier block, so no queued NoteOn matches; the release
        // still replaces a queued CC instead of being dropped.
        assert!(push_midi_event_bounded(
            &mut buffer,
            MidiEvent::note_off(1, 0, 60),
            2
        ));
        assert!(buffer
            .iter()
            .any(|event| matches!(event, MidiEvent::NoteOff { key: 60, .. })));
        assert_eq!(buffer.len(), 2);
    }
}

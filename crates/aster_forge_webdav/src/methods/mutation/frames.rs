//! The frames of a recursive mutation: one per collection level, so a failure below marks the
//! levels above it.

/// One collection level of a recursive mutation.
#[derive(Debug, Clone, Copy)]
struct Frame {
    parent: Option<FrameId>,
    failed: bool,
}

/// The id of a [`Frame`], made only by [`Frames::push`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FrameId(usize);

/// The frames of one recursive mutation. They are only appended, and an id is only made by
/// [`Self::push`], so every id the work queue holds names a frame of this arena.
#[derive(Debug, Default)]
pub(super) struct Frames(Vec<Frame>);

impl Frames {
    /// Adds a frame below `parent` and returns its id.
    pub(super) fn push(&mut self, parent: Option<FrameId>) -> FrameId {
        let id = FrameId(self.0.len());
        self.0.push(Frame {
            parent,
            failed: false,
        });
        id
    }

    /// Whether frame `id` has failed. An id past the end counts as failed, so a step never runs
    /// on a state it cannot see.
    pub(super) fn failed(&self, id: FrameId) -> bool {
        self.0.get(id.0).is_none_or(|frame| frame.failed)
    }

    /// Marks frame `id` failed.
    pub(super) fn mark_failed(&mut self, id: FrameId) {
        if let Some(frame) = self.0.get_mut(id.0) {
            frame.failed = true;
        }
    }

    /// The parent of frame `id`.
    pub(super) fn parent(&self, id: FrameId) -> Option<FrameId> {
        self.0.get(id.0).and_then(|frame| frame.parent)
    }
}

#[cfg(test)]
mod tests {
    use super::Frames;

    #[test]
    fn a_frame_fails_its_parent_only_when_marked() {
        let mut frames = Frames::default();
        let root = frames.push(None);
        let child = frames.push(Some(root));
        assert!(!frames.failed(root));
        assert!(!frames.failed(child));
        assert_eq!(frames.parent(child), Some(root));
        frames.mark_failed(child);
        assert!(frames.failed(child));
        assert!(!frames.failed(root));
    }

    #[test]
    fn an_id_past_the_end_counts_as_failed() {
        // An id past the end of `frames`; only another arena can make one.
        let mut other = Frames::default();
        other.push(None);
        let foreign = other.push(None);
        let mut frames = Frames::default();
        frames.push(None);
        assert!(frames.failed(foreign));
        assert_eq!(frames.parent(foreign), None);
        frames.mark_failed(foreign);
        assert_eq!(frames.0.len(), 1);
    }
}

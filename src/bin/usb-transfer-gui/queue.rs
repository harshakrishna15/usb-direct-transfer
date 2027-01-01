//! Keep waiting batches here until their turn. That leaves them editable and
//! lets the desktop stop the queue without canceling an in-flight transfer.
use super::{
    Command, Desktop, IndexMap, Pairing, PathBuf, QueuedItem, Summary, TransferInfo, TransferResult,
};
use eframe::egui;
use std::collections::VecDeque;
use std::mem;

pub(super) type Batch = IndexMap<PathBuf, QueuedItem>;

#[derive(Default)]
pub(super) struct SendQueue {
    pub waiting: VecDeque<Batch>,
    /// Permission to advance applies only to the current connection.
    pub running: bool,
    /// Show the queue instead of the current transfer's progress.
    pub open: bool,
    /// Scroll once to newly added files or to a restored batch.
    pub reveal: Option<usize>,
    /// Explicitly queued batches retain their boundaries even on the last retry.
    grouped: bool,
    // The peer can send a batch of its own between two local sends. Keep the
    // outgoing receipts independent of the most recent incoming receipt.
    sent: Vec<TransferInfo>,
    summary: Summary,
}

impl Desktop {
    pub(super) fn busy(&self) -> bool {
        self.sending() || self.receiving
    }

    pub(super) fn unsent_count(&self) -> usize {
        self.queue.waiting.iter().map(Batch::len).sum::<usize>() + self.queued.len()
    }

    /// Translate a visible row in the virtual list without cloning file names
    /// or rebuilding one large flat list on every frame.
    pub(super) fn unsent_row(&self, mut row: usize) -> (usize, usize, &Batch) {
        for (position, batch) in self.queue.waiting.iter().enumerate() {
            if row < batch.len() {
                return (position, row, batch);
            }
            row -= batch.len();
        }
        (self.queue.waiting.len(), row, &self.queued)
    }

    pub(super) fn remove_unsent(&mut self, position: usize, index: usize) {
        if let Some(batch) = self.queue.waiting.get_mut(position) {
            batch.shift_remove_index(index);
            if batch.is_empty() {
                self.queue.waiting.remove(position);
            }
        } else {
            self.queued.shift_remove_index(index);
        }
        self.mark_duplicate_names();
    }

    pub(super) fn enqueue_selection(&mut self) {
        if self.queued.is_empty() {
            return;
        }
        if self.busy() {
            self.queue.grouped = true;
            if self.queue.waiting.is_empty() && matches!(self.pairing, Pairing::Paired) {
                // A queue already on hold must still wait for Resume.
                self.queue.running = true;
            }
        }
        for (path, item) in &self.queued {
            item.preview.source(path);
        }
        self.queue.waiting.push_back(mem::take(&mut self.queued));
    }

    pub(super) fn send_selection(&mut self) {
        if !matches!(self.pairing, Pairing::Paired)
            || self.incoming.is_some()
            || self.busy()
            || self.picker.is_open()
        {
            return;
        }
        self.queue.grouped = !self.queue.waiting.is_empty();
        self.enqueue_selection();
        if !self.queue.waiting.is_empty() {
            self.queue.running = true;
            self.queue.open = false;
            self.error = None;
            self.result = None;
            // Dispatch after draining any session events that arrived during
            // this frame, just like subsequent batches.
            self.repaint.wake_by_ref();
        }
    }

    pub(super) fn next_send(&mut self) -> Option<Command> {
        if !self.queue.running
            || !matches!(self.pairing, Pairing::Paired)
            || self.busy()
            || self.incoming.is_some()
        {
            return None;
        }
        let Some(batch) = self.queue.waiting.pop_front() else {
            self.finish_queue();
            return None;
        };
        self.offered = batch;
        self.mark_duplicate_names();
        self.awaiting_approval = false;
        self.preparation = None;
        Some(Command::Send(
            self.offered
                .iter()
                .map(|(path, item)| item.preview.source(path).clone())
                .collect(),
        ))
    }

    pub(super) fn advance_queue(&mut self) {
        if let Some(command) = self.next_send()
            && !self.send_command(command)
        {
            self.restore_selection();
        }
    }

    fn finish_queue(&mut self) {
        self.queue.running = false;
        self.queue.open = false;
        let batches = mem::take(&mut self.queue.sent);
        let summary = mem::take(&mut self.queue.summary);
        if !batches.is_empty() && !matches!(self.result, Some(TransferResult::Canceled)) {
            self.result = Some(TransferResult::Completed {
                saved_to: None,
                summary,
                batches,
            });
        }
    }

    pub(super) fn restore_selection(&mut self) {
        self.finish_queue();
        if !self.sending() {
            return;
        }
        if self.queue.grouped {
            self.queue.waiting.push_front(mem::take(&mut self.offered));
            self.queue.reveal = Some(0);
        } else {
            // Preserve the single-transfer review workflow, including the
            // original preview if the same item was dropped again.
            for (path, item) in self.queued.drain(..) {
                self.offered.entry(path).or_insert(item);
            }
            self.queued = mem::take(&mut self.offered);
        }
        self.mark_duplicate_names();
    }

    pub(super) fn complete_transfer(
        &mut self,
        ctx: &egui::Context,
        receiving: bool,
        summary: Summary,
    ) {
        if let Some(progress) = self.progress.take()
            && let Some(batch) = self.active_batch.as_mut()
        {
            batch.metrics = progress.finish();
        }
        if receiving {
            self.receiving = false;
            self.download_preparation = None;
            self.refresh_pending(ctx);
            self.result = Some(TransferResult::Completed {
                saved_to: self.destination.clone(),
                summary,
                batches: self.active_batch.take().into_iter().collect(),
            });
        } else {
            self.offered.clear();
            self.preparation = None;
            self.awaiting_approval = false;
            self.queue.sent.extend(self.active_batch.take());
            let previous = &mut self.queue.summary;
            previous.renamed.extend(summary.renamed);
            previous.skipped.extend(summary.skipped);
            previous.additional_renamed = previous
                .additional_renamed
                .saturating_add(summary.additional_renamed);
            previous.additional_skipped = previous
                .additional_skipped
                .saturating_add(summary.additional_skipped);
            previous.reused_bytes = previous.reused_bytes.saturating_add(summary.reused_bytes);
            if !self.queue.running || self.queue.waiting.is_empty() {
                self.finish_queue();
            }
        }
    }
}

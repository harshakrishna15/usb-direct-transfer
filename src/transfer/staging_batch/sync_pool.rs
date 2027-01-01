//! Bound concurrent disk syncs and reuse workers across small-file groups.
use super::PendingFile;
use anyhow::{Context, Result};
use std::{io, sync::mpsc, thread};

const MAX_SYNC_WORKERS: usize = 16;

// Keep workers local to one transfer. Each receives at most one group at a
// time and hands back the same handles after syncing, in manifest order.
struct SyncWorker {
    jobs: mpsc::SyncSender<Vec<PendingFile>>,
    done: mpsc::Receiver<io::Result<Vec<PendingFile>>>,
    task: thread::JoinHandle<()>,
}

impl SyncWorker {
    fn start() -> io::Result<Self> {
        let (jobs, incoming) = mpsc::sync_channel::<Vec<PendingFile>>(1);
        let (finished, done) = mpsc::sync_channel(1);
        let task = thread::Builder::new()
            .name("file-sync".into())
            .spawn(move || {
                for files in incoming {
                    let synced = files.iter().try_for_each(|item| item.file.sync_all());
                    if finished.send(synced.map(|()| files)).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self { jobs, done, task })
    }
}

#[derive(Default)]
pub(super) struct SyncPool {
    workers: Vec<SyncWorker>,
}

impl SyncPool {
    pub(super) fn sync(&mut self, mut files: Vec<PendingFile>) -> Result<Vec<PendingFile>> {
        if let [single] = files.as_slice() {
            single.file.sync_all()?;
        } else if let Err(error) = self.sync_group(&mut files) {
            // Other workers can still have pending results. Join them all
            // before reporting the error so none can reach a later group.
            *self = Self::default();
            return Err(error);
        }
        Ok(files)
    }

    fn sync_group(&mut self, files: &mut Vec<PendingFile>) -> Result<()> {
        let count = files
            .len()
            .div_ceil(4)
            .clamp(4, MAX_SYNC_WORKERS)
            .min(files.len());
        while self.workers.len() < count {
            self.workers.push(SyncWorker::start()?);
        }
        let workers = &self.workers[..count];
        let mut pending = files.drain(..);
        for (i, worker) in workers.iter().enumerate() {
            let size = pending.len().div_ceil(count - i);
            let group = pending.by_ref().take(size).collect();
            worker
                .jobs
                .send(group)
                .map_err(|_| anyhow::anyhow!("File sync worker stopped"))?;
        }
        drop(pending);
        for worker in workers {
            files.extend(worker.done.recv().context("File sync worker stopped")??);
        }
        Ok(())
    }
}

impl Drop for SyncPool {
    fn drop(&mut self) {
        for worker in self.workers.drain(..) {
            drop(worker.jobs);
            drop(worker.done);
            let _ = worker.task.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group(start: usize, count: usize) -> io::Result<Vec<PendingFile>> {
        (start..start + count)
            .map(|index| {
                Ok(PendingFile {
                    index,
                    file: tempfile::tempfile()?,
                    target: index.to_string().into(),
                })
            })
            .collect()
    }

    #[test]
    fn consecutive_groups_keep_order_and_reuse_bounded_workers() -> Result<()> {
        let mut pool = SyncPool::default();
        pool.sync(group(0, 1)?)?;
        assert!(pool.workers.is_empty());
        pool.sync(group(0, super::super::GROUP_SIZE)?)?;
        let threads = |pool: &SyncPool| {
            pool.workers
                .iter()
                .map(|w| w.task.thread().id())
                .collect::<Vec<_>>()
        };
        let original = threads(&pool);
        assert_eq!(original.len(), MAX_SYNC_WORKERS);
        for size in [2, 17, 63] {
            let files = pool.sync(group(100, size)?)?;
            assert!(files.iter().map(|f| f.index).eq(100..100 + size));
            assert_eq!(threads(&pool), original);
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sync_error_cannot_mix_a_failed_group_into_a_later_one() -> Result<()> {
        let mut pool = SyncPool::default();
        let mut failed = group(0, 5)?;
        // Linux rejects fsync on /dev/null.
        failed[0].file = std::fs::File::open("/dev/null")?;
        assert!(pool.sync(failed).is_err());
        assert!(pool.workers.is_empty());
        let next = pool.sync(group(10, 5)?)?;
        assert!(next.iter().map(|f| f.index).eq(10..15));
        Ok(())
    }
}

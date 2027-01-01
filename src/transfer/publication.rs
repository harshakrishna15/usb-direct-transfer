//! Plan names, publish verified roots without overwriting existing items, and
//! recheck the saved files before the receiver acknowledges a transfer.
use super::{
    Kind, MAX_ENTRIES, Manifest, Root, Summary, delta, display_name,
    journal::{State, checked_path, stage_item, write_state},
    names::{compatible_name, numbered_name},
    path_exists, rename_noreplace, staging_batch, sync_directory, wire_path,
};
use anyhow::{Context, Result, bail, ensure};
use std::collections::{HashMap, HashSet};
use std::{fs, io, path::Path};

const PUBLICATION_BATCH_SIZE: usize = 32;

pub(super) struct Publication<'a> {
    pub directory: &'a Path,
    pub manifest: &'a Manifest,
    pub state: State,
    pub staged_roots: Vec<usize>,
    pub duplicates: delta::Duplicates,
    pub staging: staging_batch::Batch<'a>,
    pub summary: Summary,
}

impl Publication<'_> {
    pub(super) fn finish(mut self, mut tick: impl FnMut() -> Result<()>) -> Result<Summary> {
        self.plan(&mut tick)?;
        self.publish(&mut tick)?;
        self.check_saved(&mut tick)?;
        Ok(self.summary)
    }

    fn plan(&mut self, mut tick: impl FnMut() -> Result<()>) -> Result<()> {
        let stage = self.staging.stage;
        self.duplicates.verify(&mut tick)?;
        let mut reserved = HashSet::new();
        let mut choices_by_name = HashMap::new();
        for (index, root) in self.manifest.roots.iter().enumerate() {
            if self.duplicates.roots.binary_search(&index).is_ok() {
                continue;
            }
            let offset = self.staging.root_offset(index);
            let staged = self.staged_roots.binary_search(&index).is_ok();
            let saved_root = if staged {
                stage_item(stage, index)
            } else {
                self.directory.join(
                    self.state.published[index]
                        .as_deref()
                        .context("Missing saved name")?,
                )
            };
            // Check all entries before moving any root. Previously published
            // items can also change while the rest of a retry is arriving.
            let mut children = root.entries.len() - 1;
            for (i, (entry, mapped)) in root
                .entries
                .iter()
                .zip(&self.state.paths[index])
                .enumerate()
                .rev()
            {
                tick()?;
                let path = checked_path(&saved_root, mapped)?;
                let time_failed = match entry.kind {
                    Kind::File { .. } => self.staging.verify(offset + i, &path)?,
                    Kind::Directory => {
                        let failed = self.staging.record_directory(offset + i, &path, staged)?;
                        if staged {
                            // Publishing a directory moves everything inside it.
                            // All expected entries are checked individually, so
                            // counting direct children also rules out extra ones.
                            for child in fs::read_dir(&path)? {
                                tick()?;
                                child?;
                                children = children
                                    .checked_sub(1)
                                    .context("Unexpected item in a staged folder")?;
                            }
                        }
                        failed
                    }
                };
                if time_failed {
                    self.summary.skipped.push(format!(
                        "{} (modification time could not be preserved)",
                        wire_path(&root.name, &entry.relative)
                    ));
                }
            }
            if !staged {
                continue;
            }
            ensure!(children == 0, "Missing item in a staged folder");
            let folder = matches!(root.entries[0].kind, Kind::Directory);
            let choices = choices_by_name
                .entry((compatible_name(&root.name), folder))
                .or_insert_with_key(|(name, folder)| publication_names(name.clone(), *folder));
            let name = unclaimed_name(
                self.directory,
                root,
                choices,
                |candidate| reserved.contains(candidate),
                &mut tick,
            )?;
            reserved.insert(name.clone());
            self.state.published[index] = Some(name);
        }
        Ok(())
    }

    fn publish(&mut self, mut tick: impl FnMut() -> Result<()>) -> Result<()> {
        let stage = self.staging.stage;
        if self.staged_roots.len() < self.manifest.roots.len() {
            // A previous process may have stopped between a rename and its sync.
            sync_publication(self.directory, stage)?;
        }
        if !self.staged_roots.is_empty() || !self.duplicates.roots.is_empty() {
            // The journal records every destination before any staged item moves.
            // The source's presence distinguishes planned items from published ones.
            write_state(stage, &self.state)?;
        }

        // Only retire our own placeholders, after the journal points to the
        // verified existing copies. Never rename or change their metadata.
        for &index in &self.duplicates.roots {
            tick()?;
            rename_noreplace(
                &stage_item(stage, index),
                &stage.join(format!(".partial-duplicate-{index}")),
            )?;
        }
        if !self.duplicates.roots.is_empty() {
            sync_directory(stage)?;
        }

        for group in self.staged_roots.chunks(PUBLICATION_BATCH_SIZE) {
            publish_group(
                self.directory,
                &mut self.staging,
                &mut self.state,
                &self.manifest.roots,
                group,
                &mut tick,
            )?;
        }

        Ok(())
    }

    fn check_saved(&mut self, mut tick: impl FnMut() -> Result<()>) -> Result<()> {
        for (index, root) in self.manifest.roots.iter().enumerate() {
            tick()?;
            let saved = self.state.published[index]
                .as_deref()
                .context("Missing saved name")?;
            let saved_root = self.directory.join(saved);
            let offset = self.staging.root_offset(index);
            let duplicate = self.duplicates.roots.binary_search(&index).is_ok();
            for (i, (entry, mapped)) in root
                .entries
                .iter()
                .zip(&self.state.paths[index])
                .enumerate()
            {
                if !duplicate {
                    tick()?;
                    let mut path = saved_root.clone();
                    path.extend(mapped);
                    self.staging.verify(offset + i, &path)?;
                }
                let original_name = entry
                    .relative
                    .last()
                    .map_or(root.name.as_str(), String::as_str);
                let saved_name = mapped.last().map_or(saved, String::as_str);
                if original_name != saved_name {
                    let original = wire_path(&root.name, &entry.relative);
                    let published = wire_path(saved, mapped);
                    self.summary
                        .renamed
                        .push(format!("{original} -> {published}"));
                }
            }
        }
        self.duplicates.verify(&mut tick)?;
        Ok(())
    }
}

fn publication_names(name: String, folder: bool) -> impl Iterator<Item = String> {
    (1..=MAX_ENTRIES).map(move |copy| numbered_name(&name, folder, copy))
}

fn unclaimed_name(
    directory: &Path,
    root: &Root,
    choices: impl Iterator<Item = String>,
    reserved: impl Fn(&str) -> bool,
    mut tick: impl FnMut() -> Result<()>,
) -> Result<String> {
    for name in choices {
        tick()?;
        if !reserved(&name) && !path_exists(&directory.join(&name))? {
            return Ok(name);
        }
    }
    bail!("Too many items share the name {}", display_name(&root.name))
}

pub(super) fn publish_group(
    directory: &Path,
    staging: &mut staging_batch::Batch<'_>,
    state: &mut State,
    roots: &[Root],
    indices: &[usize],
    mut tick: impl FnMut() -> Result<()>,
) -> Result<()> {
    let stage = staging.stage;
    let mut moved = false;
    let published = (|| -> Result<()> {
        for &index in indices {
            let root = &roots[index];
            let offset = staging.root_offset(index);
            let source = stage_item(stage, index);
            let mut choices = None;
            loop {
                tick()?;
                let destination = directory.join(
                    state.published[index]
                        .as_deref()
                        .context("Missing destination in the publication journal")?,
                );
                staging.verify(offset, &source)?;
                match rename_noreplace(&source, &destination) {
                    Ok(()) => {
                        moved = true;
                        staging.record_rename(offset, &destination)?;
                        break;
                    }
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                        // The journal write also syncs the staging directory.
                        // Flush earlier destinations before writing a new name.
                        if moved {
                            sync_publication(directory, stage)?;
                            moved = false;
                        }
                        let choices = choices.get_or_insert_with(|| {
                            publication_names(
                                compatible_name(&root.name),
                                matches!(root.entries[0].kind, Kind::Directory),
                            )
                        });
                        let name = unclaimed_name(directory, root, choices, |_| false, &mut tick)?;
                        state.published[index] = Some(name);
                        write_state(stage, state)?;
                    }
                    Err(error) => {
                        return Err(error).context("Cannot safely publish the received item");
                    }
                }
            }
        }
        Ok(())
    })();
    // Finish syncing the names that moved if cancellation or an error stopped
    // the rest of the group. The journal still covers the entire batch.
    let synced = if moved {
        sync_publication(directory, stage)
    } else {
        Ok(())
    };
    published.and(synced)
}

fn sync_publication(directory: &Path, stage: &Path) -> Result<()> {
    sync_directory(directory)?;
    sync_directory(stage)
}

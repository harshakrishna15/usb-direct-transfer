//! Durable transfer records and the corresponding private staging layout.
use super::{
    Kind, MAX_ENTRIES, Manifest, STAGING_DIRECTORY, directory_exists, display_name, display_path,
    is_directory, is_false, is_regular, metadata_if_present,
    names::{compatible_name, numbered_name},
    open_regular, path_exists, rename_noreplace, require_directory, resume, sync_directory,
    validate_local_component,
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

const STATE_VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
pub(super) struct State {
    version: u32,
    #[serde(default)]
    pub(super) paths: Vec<Vec<Vec<String>>>,
    #[serde(default)]
    pub(super) published: Vec<Option<String>>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub(super) streaming: bool,
}

pub(super) fn initialize_stage(
    base: &Path,
    stage: &Path,
    manifest: &Manifest,
    mut tick: impl FnMut() -> Result<()>,
) -> Result<State> {
    remove_temporary_entries(base, ".initial-")?;
    let temp = tempfile::Builder::new()
        .prefix(".initial-")
        .tempdir_in(base)?;
    let mut state = State {
        version: STATE_VERSION,
        paths: Vec::new(),
        published: vec![None; manifest.roots.len()],
        streaming: manifest.is_streaming(),
    };
    for (index, root) in manifest.roots.iter().enumerate() {
        let item = stage_item(temp.path(), index);
        let mut paths = Vec::new();
        let mut mapped_paths = HashMap::new();
        for entry in &root.entries {
            tick()?;
            let folder = matches!(entry.kind, Kind::Directory);
            let mapped = if let Some((component, parent)) = entry.relative.split_last() {
                let parent: &Vec<String> = &mapped_paths[parent];
                let parent_path = checked_path(&item, parent)?;
                let name = reserve_name(&parent_path, component, folder)?;
                let mut relative = parent.clone();
                relative.push(name);
                relative
            } else {
                create_item(&item, folder)?;
                Vec::new()
            };
            mapped_paths.insert(entry.relative.as_slice(), mapped.clone());
            paths.push(mapped);
        }
        state.paths.push(paths);
    }
    write_state(temp.path(), &state)?;
    rename_noreplace(temp.path(), stage)?;
    sync_directory(base)?;
    Ok(state)
}

pub(super) fn validate_state(state: &State, manifest: &Manifest) -> Result<()> {
    ensure!(
        state.paths.len() == manifest.roots.len() && state.published.len() == manifest.roots.len(),
        "Corrupted staging state"
    );
    for ((paths, saved), root) in state
        .paths
        .iter()
        .zip(&state.published)
        .zip(&manifest.roots)
    {
        if let Some(saved) = saved {
            validate_local_component(saved)?;
            ensure!(
                saved != STAGING_DIRECTORY
                    && saved_name_matches(&root.name, saved, &root.entries[0].kind),
                "Invalid saved destination"
            );
        }
        ensure!(
            paths.len() == root.entries.len(),
            "Corrupted staged path count"
        );
        let mut parents = HashMap::new();
        let mut unique_paths = HashSet::new();
        for (entry, mapped) in root.entries.iter().zip(paths) {
            ensure!(
                mapped.len() == entry.relative.len(),
                "Corrupted staged path"
            );
            if let (Some((original, source_parent)), Some((name, saved_parent))) =
                (entry.relative.split_last(), mapped.split_last())
            {
                validate_local_component(name)?;
                ensure!(
                    saved_name_matches(original, name, &entry.kind),
                    "Invalid staged filename"
                );
                ensure!(
                    parents.get(source_parent) == Some(&saved_parent),
                    "Corrupted staged parent"
                );
            }
            ensure!(
                unique_paths.insert(mapped.as_slice()),
                "Duplicate staged file"
            );
            parents.insert(entry.relative.as_slice(), mapped.as_slice());
        }
    }
    Ok(())
}

pub(super) fn legacy_progress_matches(
    destination: &Path,
    stage: &Path,
    state: &State,
    manifest: &Manifest,
) -> Result<bool> {
    let mut file_index = 0;
    let mut has_progress = false;
    for (index, root) in manifest.roots.iter().enumerate() {
        let mut location = stage_item(stage, index);
        if let Some(saved) = &state.published[index]
            && !path_exists(&location)?
        {
            location = destination.join(saved);
        }
        for (entry, mapped) in root.entries.iter().zip(&state.paths[index]) {
            let index = file_index;
            file_index += 1;
            if let Kind::File { bytes, .. } = &entry.kind {
                let path = match checked_path(&location, mapped) {
                    Ok(path) => path,
                    Err(_) => return Ok(false),
                };
                for (path, partial) in [(path, false), (resume::path(stage, index), true)] {
                    if let Some(metadata) = metadata_if_present(&path)?
                        && is_regular(&metadata)
                        && metadata.len() > 0
                    {
                        let size_matches = if partial {
                            metadata.len() <= *bytes
                        } else {
                            metadata.len() == *bytes
                        };
                        if !size_matches {
                            return Ok(false);
                        }
                        has_progress = true;
                    }
                }
            }
        }
    }
    Ok(has_progress)
}

fn saved_name_matches(original: &str, saved: &str, kind: &Kind) -> bool {
    let original = compatible_name(original);
    let folder = matches!(kind, Kind::Directory);
    saved == numbered_name(&original, folder, 1)
        || saved.match_indices(" (").any(|(offset, _)| {
            saved[offset + 2..]
                .split_once(')')
                .and_then(|(copy, _)| copy.parse::<usize>().ok())
                .is_some_and(|copy| {
                    (2..=MAX_ENTRIES).contains(&copy)
                        && saved == numbered_name(&original, folder, copy)
                })
        })
}

pub(super) fn stage_item(stage: &Path, index: usize) -> PathBuf {
    stage.join(index.to_string())
}

pub(super) fn write_state(stage: &Path, state: &State) -> Result<()> {
    let mut temp = tempfile::Builder::new()
        .prefix(".state-")
        .tempfile_in(stage)?;
    {
        let mut writer = io::BufWriter::new(temp.as_file_mut());
        serde_json::to_writer(&mut writer, state)?;
        writer.flush()?;
    }
    temp.as_file().sync_all()?;
    temp.persist(stage.join("state.json"))
        .map_err(|error| error.error)?;
    sync_directory(stage)
}

fn remove_temporary_entries(directory: &Path, prefix: &str) -> Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if !entry.file_name().to_string_lossy().starts_with(prefix) {
            continue;
        }
        let metadata = fs::symlink_metadata(entry.path())?;
        if is_directory(&metadata) {
            fs::remove_dir_all(entry.path())?;
        } else if is_regular(&metadata) {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

pub(super) fn checked_path(root: &Path, mapped: &[String]) -> Result<PathBuf> {
    let mut path = root.to_path_buf();
    for component in mapped {
        require_directory(&path)?;
        validate_local_component(component)?;
        path.push(component);
    }
    Ok(path)
}

fn reserve_name(parent: &Path, original: &str, folder: bool) -> Result<String> {
    let base = compatible_name(original);
    for copy in 1..=MAX_ENTRIES {
        let name = numbered_name(&base, folder, copy);
        let candidate = parent.join(&name);
        match create_item(&candidate, folder) {
            Ok(()) => return Ok(name),
            Err(error)
                if error.kind() == io::ErrorKind::AlreadyExists
                    || path_exists(&candidate).unwrap_or(false) =>
            {
                continue;
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("Cannot stage {}", display_path(&candidate)));
            }
        }
    }
    bail!("Too many items share the name {}", display_name(original))
}

fn create_item(path: &Path, folder: bool) -> io::Result<()> {
    if folder {
        fs::create_dir(path)
    } else {
        File::create_new(path).map(drop)
    }
}

// Missing or malformed records can be set aside. A read error, a link, or an
// unknown format must stop the operation without changing anything on disk.
pub(super) fn read_state(stage: &Path) -> Result<Option<State>> {
    let path = stage.join("state.json");
    if !path_exists(&path)? {
        return Ok(None);
    }
    let file = open_regular(&path)?;
    let state: State = match serde_json::from_reader(io::BufReader::new(file)) {
        Ok(state) => state,
        Err(error) if !error.is_io() => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure!(state.version == STATE_VERSION, "Unsupported staging format");
    if state.paths.is_empty()
        || state.paths.len() != state.published.len()
        || state
            .paths
            .iter()
            .any(|root| !root.first().is_some_and(Vec::is_empty))
    {
        return Ok(None);
    }
    Ok(Some(state))
}

pub(super) enum Start {
    New,
    Resumed,
    Restarted,
}

pub(super) fn open_or_create(
    base: &Path,
    stage: &Path,
    manifest: &Manifest,
    tick: impl FnMut() -> Result<()>,
) -> Result<(State, Start)> {
    let start = if directory_exists(stage)? {
        if let Some(state) = read_state(stage)?
            && validate_state(&state, manifest).is_ok()
        {
            remove_temporary_entries(stage, ".partial-")?;
            remove_temporary_entries(stage, ".state-")?;
            return Ok((state, Start::Resumed));
        }
        set_aside(base, stage)?;
        Start::Restarted
    } else {
        Start::New
    };
    let state = initialize_stage(base, stage, manifest, tick)?;
    Ok((state, start))
}

// The caller holds the destination lock. Without a trustworthy record we
// cannot tell which files belong to the transfer. Preserve the whole tree
// under a non-transfer name and never replace an earlier recovery folder.
pub(super) fn set_aside(base: &Path, stage: &Path) -> Result<()> {
    let id = stage
        .file_name()
        .context("Missing transfer ID")?
        .to_string_lossy();
    for n in 1..=MAX_ENTRIES {
        let saved = base.join(format!(".damaged-{id}-{n}"));
        match rename_noreplace(stage, &saved) {
            Ok(()) => return sync_directory(base),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error).context("Cannot set aside damaged transfer data"),
        }
    }
    bail!("Too many damaged transfer folders for this selection")
}

//! Merging the trees of two commits in memory, with the inputs that git's merge has, and refusing
//! what git may merge in another way.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};

use gix::ObjectId;
use gix::bstr::{BStr, BString, ByteSlice};
use gix::merge::plumbing as merge;
use gix::objs::Write;
use gix::objs::tree::EntryMode;
use gix::revision::plumbing::merge_base;
use gix::worktree::stack::state::attributes::Source;
use merge::blob::builtin_driver::text;
use merge::tree::{Conflict, DirectoryRenames, Resolution, TreatAsUnresolved};

use super::Error;
use super::lines::How;
use super::renames::{self, Search, paths_of};
use super::settings::ForCommit;
use crate::checkout::{engine, global_attributes};
use crate::shallow::{Boundary, Cut};

type Graph<'a> = gix::revwalk::Graph<'a, 'a, gix::revwalk::graph::Commit<merge_base::Flags>>;

/// The merge bases of `ours` and `theirs`, where history ends at `boundary`.
pub(super) fn bases(
    repo: &gix::Repository,
    boundary: &Boundary,
    ours: ObjectId,
    theirs: ObjectId,
) -> Result<Vec<ObjectId>, Error> {
    // gix does not use it in shallow repositories, as it has the parents beyond the boundary.
    let cache = repo.commit_graph_if_enabled().map_err(Error::objects)?;
    let mut graph = Graph::new(Cut { repo, boundary }, cache.as_ref());
    let bases =
        gix::revision::plumbing::merge_base(ours, &[theirs], &mut graph).map_err(Error::objects)?;
    Ok(bases.into_iter().flatten().collect())
}

/// The commits to merge.
pub(super) struct Sides<'a> {
    pub(super) ours: ObjectId,
    pub(super) theirs: ObjectId,
    /// How the caller wrote `theirs`.
    pub(super) name: &'a BStr,
}

/// A tree without conflicts, whose new objects are in memory.
pub(super) struct Merged {
    repo: gix::Repository,
    pub(super) tree: ObjectId,
}

/// Merge the commits `sides`, whose index is that of `HEAD`. This writes nothing.
pub(super) fn merge(
    repo: &gix::Repository,
    sides: &Sides<'_>,
    settings: &ForCommit,
    boundary: &Boundary,
    should_interrupt: &AtomicBool,
) -> Result<Merged, Error> {
    global_attributes::check_for_merge(repo, &|driver| {
        settings.binary_diff_drivers.contains(driver)
    })?;
    let mut repo = global_attributes::apply(repo)?.with_object_memory();
    repo.object_cache_size_if_unset(64 * 1024 * 1024);
    let cache = repo.commit_graph_if_enabled().map_err(Error::objects)?;
    let tree = {
        let graph = Graph::new(
            Cut {
                repo: &repo,
                boundary,
            },
            cache.as_ref(),
        );
        Merger::new(&repo, sides, settings, graph, should_interrupt)?.merge(sides)?
    };
    Ok(Merged { repo, tree })
}

impl Merged {
    /// Fail if a file that the merge changes in `head_tree` is missing, as in a partial clone: the
    /// checkout would fail after it wrote others.
    pub(super) fn check_files(&self, head_tree: ObjectId) -> Result<(), Error> {
        let (_, changed) = renames::changes(&self.repo, head_tree, self.tree)?;
        for (path, (mode, id)) in changed {
            if !mode.is_commit() && !self.repo.has_object(id) {
                return Err(Error::objects(format!(
                    "the object {id} of '{path}' is missing"
                )));
            }
        }
        Ok(())
    }

    /// Write the objects that the merge made and that the tree leads to into `repo`. What only the
    /// merge bases needed is left out.
    pub(super) fn write(
        mut self,
        repo: &gix::Repository,
        should_interrupt: &AtomicBool,
    ) -> Result<ObjectId, Error> {
        let made = self.repo.objects.take_object_memory().unwrap_or_default();
        let mut written = HashSet::new();
        // Each tree is there twice: to find what is below it, and to write it after that.
        let mut pending = vec![(self.tree, false)];
        while let Some((id, is_complete)) = pending.pop() {
            check_interrupt(should_interrupt)?;
            // What was not made here is there already, or need not be, as the commit of a
            // submodule.
            let Some((kind, data)) = made.get(&id) else {
                continue;
            };
            if written.contains(&id) {
                continue;
            }
            if kind.is_tree() && !is_complete {
                pending.push((id, true));
                for entry in gix::objs::TreeRefIter::from_bytes(data, id.kind()) {
                    pending.push((entry.map_err(Error::objects)?.oid.to_owned(), false));
                }
                continue;
            }
            if !repo.has_object(id) {
                repo.objects
                    .write_buf(*kind, data)
                    .map_err(Error::objects)?;
            }
            written.insert(id);
        }
        Ok(self.tree)
    }
}

fn check_interrupt(should_interrupt: &AtomicBool) -> Result<(), Error> {
    if should_interrupt.load(Ordering::Relaxed) {
        Err(Error::Interrupted)
    } else {
        Ok(())
    }
}

/// How git merges the content of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Driver {
    Text,
    Binary,
    Union,
    /// One of the configuration, which git runs, or fails on if it has no command.
    Configured,
}

struct Merger<'a> {
    repo: &'a gix::Repository,
    settings: &'a ForCommit,
    should_interrupt: &'a AtomicBool,
    options: merge::tree::Options,
    graph: Graph<'a>,
    blobs: merge::blob::Platform,
    /// For the similarity of files.
    diff: gix::diff::blob::Platform,
    /// The attributes by which git merges: those of the files in the worktree.
    attributes: gix::AttributeStack<'a>,
    /// Those by which it finds renamed files: also those of the index.
    diff_attributes: gix::AttributeStack<'a>,
    /// The directories whose attribute files were checked, and the trees they are from.
    checked_dirs: BTreeSet<BString>,
    checked_trees: HashSet<ObjectId>,
}

impl<'a> Merger<'a> {
    fn new(
        repo: &'a gix::Repository,
        sides: &Sides<'_>,
        settings: &'a ForCommit,
        graph: Graph<'a>,
        should_interrupt: &'a AtomicBool,
    ) -> Result<Self, Error> {
        // git's merge reads the attribute `merge` from the files of the worktree, and not from the
        // index.
        let no_index = gix::index::State::new(repo.object_hash());
        let attributes = || {
            repo.attributes_only(&no_index, Source::WorktreeThenIdMapping)
                .map_err(Error::objects)
        };
        let filter = gix::filter::plumbing::Pipeline::new(
            repo.command_context().map_err(Error::objects)?,
            repo.object_hash(),
            Default::default(),
        );
        let blobs = merge::blob::Platform::new(
            merge::blob::Pipeline::new(Default::default(), filter, Default::default()),
            merge::blob::pipeline::Mode::ToGit,
            attributes()?.detach(),
            // Files that one of these applies to are refused.
            Vec::new(),
            merge::blob::platform::Options {
                default_driver: settings.default_driver.clone(),
            },
        );
        // It reads `diff`, which decides whether files are binary where it compares them, from the
        // files of the worktree, and then from the index, which is that of `HEAD`.
        let head_tree = tree_of(repo, sides.ours)?;
        let index = repo.index_from_tree(&head_tree).map_err(Error::objects)?;
        engine::check_attribute_blobs(repo, &[&index])?;
        let similarity = || {
            repo.attributes_only(&index, Source::WorktreeThenIdMapping)
                .map_err(Error::objects)
        };
        let diff = gix::diff::resource_cache(
            repo,
            gix::diff::blob::pipeline::Mode::ToGit,
            similarity()?.detach(),
            Default::default(),
        )
        .map_err(Error::objects)?;
        let options = merge::tree::Options {
            directory_renames: settings.directory_renames,
            rewrites: settings.renames.map(|limit| gix::diff::Rewrites {
                copies: None,
                percentage: Some(0.5),
                limit: limit as usize,
                track_empty: false,
            }),
            blob_merge: merge::blob::platform::merge::Options {
                is_virtual_ancestor: false,
                resolve_binary_with: None,
                text: text::Options {
                    diff_algorithm: settings.algorithm,
                    conflict: text::Conflict::Keep {
                        style: settings.conflict_style,
                        marker_size: text::Conflict::DEFAULT_MARKER_SIZE
                            .try_into()
                            .expect("it is not zero"),
                    },
                },
            },
            ..Default::default()
        };
        Ok(Merger {
            repo,
            settings,
            should_interrupt,
            options,
            graph,
            blobs,
            diff,
            attributes: attributes()?,
            diff_attributes: similarity()?,
            checked_dirs: BTreeSet::new(),
            checked_trees: HashSet::new(),
        })
    }

    /// Merge `sides`, and return the id of the tree, which is in memory.
    fn merge(&mut self, sides: &Sides<'_>) -> Result<ObjectId, Error> {
        let (ours, theirs) = (sides.ours, sides.theirs);
        self.check_attribute_files(ours)?;
        self.check_attribute_files(theirs)?;
        self.check_bases(ours, theirs, false)?;
        check_interrupt(self.should_interrupt)?;

        let mut asked = false;
        let mut submodule = |_: &BStr, _: merge::submodule::Query<'_>| {
            asked = true;
            Ok(None)
        };
        let labels = text::Labels {
            ancestor: None,
            current: Some("HEAD".into()),
            other: Some(sides.name),
        };
        let context = merge::tree::Context {
            submodule: Some(&mut submodule),
        };
        let mut merged = self.commits(ours, theirs, labels, context)?;
        check_interrupt(self.should_interrupt)?;
        if asked {
            return Err(Error::Unsupported(
                "a submodule that both sides moved to another commit, for which git looks at its \
                 history"
                    .into(),
            ));
        }
        self.check(&merged, ours, theirs)?;
        if merged
            .tree_merge
            .has_unresolved_conflicts(TreatAsUnresolved::git())
        {
            return Err(Error::Conflicts {
                paths: self.conflicting_paths(&merged.tree_merge),
            });
        }
        merged
            .tree_merge
            .tree
            .write(|tree| self.repo.objects.write(tree))
            .map_err(Error::objects)
    }

    fn commits(
        &mut self,
        ours: ObjectId,
        theirs: ObjectId,
        labels: text::Labels<'_>,
        context: merge::tree::Context<'_>,
    ) -> Result<merge::commit::Outcome<'a>, Error> {
        let repo = self.repo;
        merge::commit(
            ours,
            theirs,
            labels,
            &mut self.graph,
            &mut self.diff,
            &mut self.blobs,
            &repo.objects,
            &mut |id| abbreviated(repo, id),
            context,
            merge::commit::Options {
                // The caller made sure that there is one, or that none is needed.
                allow_missing_merge_base: true,
                tree_merge: self.options.clone(),
                use_first_merge_base: false,
            },
        )
        .map_err(Error::objects)
    }

    /// Check the merge bases of `a` and `b`, and merging them with each other as gix does: one
    /// after the other, and their own merge bases first.
    fn check_bases(&mut self, a: ObjectId, b: ObjectId, is_nested: bool) -> Result<(), Error> {
        let found = gix::revision::plumbing::merge_base(a, &[b], &mut self.graph)
            .map_err(Error::objects)?;
        let mut bases: Vec<ObjectId> = found.into_iter().flatten().collect();
        if bases.is_empty() && is_nested {
            return Err(Error::Unsupported(
                "several merge bases that have no history in common".into(),
            ));
        }
        for base in &bases {
            self.check_attribute_files(*base)?;
        }
        if bases.len() > 1 && self.options.directory_renames == DirectoryRenames::Enabled {
            return Err(Error::Unsupported(
                "several merge bases with merge.directoryRenames=true".into(),
            ));
        }
        let Some(mut merged) = bases.pop() else {
            return Ok(());
        };
        while let Some(next) = bases.pop() {
            check_interrupt(self.should_interrupt)?;
            self.check_bases(merged, next, true)?;
            let out = self.commits(merged, next, Default::default(), Default::default())?;
            self.check(&out, merged, next)?;
            if out
                .tree_merge
                .has_unresolved_conflicts(TreatAsUnresolved::git())
            {
                return Err(Error::Unsupported(
                    "several merge bases that conflict with each other, so that files with \
                     conflict markers would be the base of the merge"
                        .into(),
                ));
            }
            let repo = self.repo;
            merged = merge::commit::virtual_merge_base(
                merged,
                next,
                Vec::new(),
                &mut self.graph,
                &mut self.diff,
                &mut self.blobs,
                &repo.objects,
                &mut |id| abbreviated(repo, id),
                Default::default(),
                self.options.clone(),
            )
            .map_err(Error::objects)?
            .commit_id;
        }
        Ok(())
    }

    /// Refuse the merge `out` of `ours` and `theirs` where git may merge in another way, whether it
    /// has conflicts or not: git may have none.
    fn check(
        &mut self,
        out: &merge::commit::Outcome<'_>,
        ours: ObjectId,
        theirs: ObjectId,
    ) -> Result<(), Error> {
        let conflicts = &out.tree_merge.conflicts;
        if self.options.directory_renames == DirectoryRenames::Enabled
            && conflicts.iter().any(|conflict| {
                matches!(
                    conflict.resolution,
                    Ok(Resolution::SourceLocationAffectedByRename { .. }
                        | Resolution::OursModifiedTheirsRenamedAndChangedThenRename {
                            final_location: Some(_),
                            ..
                        })
                )
            })
        {
            return Err(Error::Unsupported(
                "files moved along with a renamed directory by merge.directoryRenames=true".into(),
            ));
        }
        self.check_drivers(conflicts)?;
        let Some(limit) = self.settings.renames else {
            return Ok(());
        };
        let trees = [tree_of(self.repo, ours)?, tree_of(self.repo, theirs)?];
        let base = out.merge_base_tree_id;
        let changed = [
            renames::changes(self.repo, base, trees[0])?,
            renames::changes(self.repo, base, trees[1])?,
        ];
        let mut search = Search {
            repo: self.repo,
            diff: &mut self.diff,
            attributes: &mut self.diff_attributes,
            diff_drivers: &self.settings.diff_drivers,
            should_interrupt: self.should_interrupt,
        };
        if let Some(problem) = search.problem(&changed, trees, limit)? {
            return Err(Error::Unsupported(problem.into()));
        }
        if search.merged_same_files(conflicts, trees)? {
            return Err(Error::Unsupported(
                "a file renamed to a path where both sides have the same file".into(),
            ));
        }
        for path in renames::merged_twice(&changed) {
            if self.driver(path.as_bstr())? != Driver::Text
                || self.settings.conflict_style != text::ConflictStyle::Merge
            {
                return Err(Error::Unsupported(format!(
                    "'{path}', as a file may be renamed to where both sides added one, and git may \
                     merge the lines of the two in another way"
                )));
            }
        }
        Ok(())
    }

    /// Refuse files whose content is merged if a driver of the configuration may apply, or if the
    /// attributes of their paths differ: git takes those of the path of the result, and gix those
    /// of our path.
    fn check_drivers(&mut self, conflicts: &[Conflict]) -> Result<(), Error> {
        let paths: Vec<Vec<&BStr>> = conflicts.iter().map(all_paths).collect();
        let mut with_path: HashMap<&BStr, Vec<usize>> = HashMap::new();
        for (at, paths) in paths.iter().enumerate() {
            for path in paths {
                with_path.entry(path).or_default().push(at);
            }
        }
        // Conflicts that share a path count together, also through others.
        let mut seen = vec![false; conflicts.len()];
        for first in 0..conflicts.len() {
            if std::mem::replace(&mut seen[first], true) {
                continue;
            }
            let (mut pending, mut related) = (vec![first], BTreeSet::new());
            let mut merged = Vec::new();
            while let Some(at) = pending.pop() {
                if conflicts[at].content_merge().is_some() {
                    merged.push(at);
                }
                for path in &paths[at] {
                    if related.insert(*path) {
                        for other in &with_path[path] {
                            if !std::mem::replace(&mut seen[*other], true) {
                                pending.push(*other);
                            }
                        }
                    }
                }
            }
            if merged.is_empty() {
                continue;
            }
            let mut drivers = HashMap::new();
            for path in related {
                drivers.entry(self.driver(path)?).or_insert(path);
            }
            if let Some(path) = drivers.get(&Driver::Configured) {
                return Err(Error::Unsupported(format!(
                    "a merge driver of the configuration for '{path}'"
                )));
            }
            if drivers.len() > 1 {
                return Err(Error::Unsupported(format!(
                    "a renamed file '{}' whose merge attribute differs between its paths",
                    conflicts[first].ours.location()
                )));
            }
            if let Some(driver) = drivers.into_keys().next() {
                for at in merged {
                    self.check_lines(&conflicts[at], driver)?;
                }
            }
        }
        Ok(())
    }

    /// Refuse a file whose lines git may merge in another way.
    fn check_lines(&self, conflict: &Conflict, driver: Driver) -> Result<(), Error> {
        use gix::diff::tree_with_rewrites::Change;

        let how = How {
            algorithm: self.settings.algorithm,
            style: self.settings.conflict_style,
            is_union: driver == Driver::Union,
        };
        if driver == Driver::Binary || how.is_safe() {
            return Ok(());
        }
        // Symbolic links have no lines: one that both sides changed is a conflict.
        if [&conflict.ours, &conflict.theirs]
            .iter()
            .all(|change| change.entry_mode().is_link())
        {
            return Ok(());
        }
        let nothing = ObjectId::empty_blob(self.repo.object_hash());
        // Without a file to start from, git and gix merge with an empty one.
        let before = |mode: &EntryMode, id: &ObjectId| if mode.is_blob() { *id } else { nothing };
        let ids = |change: &Change| match change {
            Change::Addition { id, entry_mode, .. } => Some((nothing, *entry_mode, *id)),
            Change::Modification {
                previous_id,
                previous_entry_mode,
                id,
                entry_mode,
                ..
            } => Some((before(previous_entry_mode, previous_id), *entry_mode, *id)),
            Change::Rewrite {
                source_id,
                source_entry_mode,
                id,
                entry_mode,
                ..
            } => Some((before(source_entry_mode, source_id), *entry_mode, *id)),
            Change::Deletion { .. } => None,
        };
        let ids = |change| {
            let (before, mode, after) = ids(change)?;
            mode.is_blob().then_some((before, after))
        };
        let may_differ = match (ids(&conflict.ours), ids(&conflict.theirs)) {
            (Some((base, ours)), Some((same_base, theirs))) if base == same_base => {
                let [base, ours, theirs] = [self.blob(base)?, self.blob(ours)?, self.blob(theirs)?];
                let files = [&base[..], &ours, &theirs];
                // git merges no lines of binary files.
                let is_binary = |data: &&[u8]| data[..data.len().min(8000)].contains(&0);
                !files.iter().any(is_binary) && how.may_differ(files)
            }
            _ => true,
        };
        if may_differ {
            return Err(Error::Unsupported(format!(
                "overlapping changes of '{}' that git may merge in another way",
                conflict.ours.location()
            )));
        }
        Ok(())
    }

    fn blob(&self, id: ObjectId) -> Result<Vec<u8>, Error> {
        if id == ObjectId::empty_blob(self.repo.object_hash()) {
            return Ok(Vec::new());
        }
        let blob = self.repo.find_object(id).map_err(Error::objects)?;
        Ok(blob.detach().data)
    }

    fn driver(&mut self, path: &BStr) -> Result<Driver, Error> {
        use gix::attrs::StateRef;

        let mut found = self.attributes.selected_attribute_matches(["merge"]);
        self.attributes
            .at_entry(path, None)
            .map_err(Error::objects)?
            .matching_attributes(&mut found);
        let state = found.iter_selected().next().map(|m| m.assignment.state);
        let name = match state {
            Some(StateRef::Set) => return Ok(Driver::Text),
            Some(StateRef::Unset) => return Ok(Driver::Binary),
            Some(StateRef::Value(name)) => Some(name.as_bstr()),
            Some(StateRef::Unspecified) | None => self
                .settings
                .default_driver
                .as_ref()
                .map(|name| name.as_bstr()),
        };
        Ok(match name {
            Some(name) if self.settings.drivers.contains(name) => Driver::Configured,
            Some(name) if name == "binary" => Driver::Binary,
            Some(name) if name == "union" => Driver::Union,
            _ => Driver::Text,
        })
    }

    /// Refuse attribute files of the worktree that git and gix read differently, in the directories
    /// of the tree of `commit`. The checkout refuses them too, but they decide what conflicts.
    fn check_attribute_files(&mut self, commit: ObjectId) -> Result<(), Error> {
        let tree = tree_of(self.repo, commit)?;
        if !self.checked_trees.insert(tree) {
            return Ok(());
        }
        let Some(workdir) = self.repo.workdir() else {
            return Ok(());
        };
        let mut dirs: BTreeSet<BString> = self
            .repo
            .find_tree(tree)
            .map_err(Error::objects)?
            .traverse()
            .breadthfirst
            .files()
            .map_err(Error::objects)?
            .into_iter()
            .filter(|entry| entry.mode.is_tree())
            .map(|entry| entry.filepath)
            .collect();
        dirs.insert(BString::default());
        let new: BTreeSet<&BStr> = dirs
            .iter()
            .filter(|dir| !self.checked_dirs.contains(*dir))
            .map(|dir| dir.as_bstr())
            .collect();
        engine::check_worktree_attribute_files(workdir, &new)?;
        engine::check_attribute_links_in(workdir, &new)?;
        self.checked_dirs.append(&mut dirs);
        Ok(())
    }

    /// The paths with a conflict: those with several stages in the index of the merge.
    fn conflicting_paths(&self, out: &merge::tree::Outcome<'_>) -> Vec<BString> {
        let how = TreatAsUnresolved::git();
        let mut paths = BTreeSet::new();
        // Only the paths are of interest, whether a filesystem can have them or not.
        let any_path = gix::validate::path::component::Options {
            protect_windows: false,
            protect_hfs: false,
            protect_ntfs: false,
        };
        if let Ok(index) = out.index.to_index(how, None, &self.repo.objects, any_path) {
            for entry in index.entries() {
                if entry.stage_raw() != 0 {
                    paths.insert(entry.path(&index).to_owned());
                }
            }
        }
        if paths.is_empty() {
            for conflict in out.conflicts.iter().filter(|c| c.is_unresolved(how)) {
                paths.insert(conflict.ours.location().to_owned());
                paths.insert(conflict.theirs.location().to_owned());
            }
        }
        paths.into_iter().collect()
    }
}

/// The paths that decide how the file of `conflict` is merged.
fn all_paths(conflict: &Conflict) -> Vec<&BStr> {
    let mut paths = paths_of(conflict).to_vec();
    if let Ok(
        Resolution::SourceLocationAffectedByRename { final_location }
        | Resolution::OursModifiedTheirsRenamedAndChangedThenRename {
            final_location: Some(final_location),
            ..
        },
    ) = &conflict.resolution
    {
        paths.push(final_location.as_bstr());
    }
    paths
}

fn tree_of(repo: &gix::Repository, commit: ObjectId) -> Result<ObjectId, Error> {
    let commit = repo.find_commit(commit).map_err(Error::objects)?;
    Ok(commit.tree_id().map_err(Error::objects)?.detach())
}

fn abbreviated(repo: &gix::Repository, id: &gix::oid) -> String {
    use gix::prelude::ObjectIdExt;

    id.to_owned().attach(repo).shorten_or_id().to_string()
}

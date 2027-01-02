//! Writing the pack sent to the remote.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};

use gix::parallel::Finalize;
use gix_pack::data::output;

use super::Error;

/// Write a pack containing `ids` to `out`.
///
/// Deltas already present in local packs are reused. If the remote does not accept offset deltas
/// (`ofs_delta` is false), deltas are not reused and every object is written whole, since reused
/// deltas are always written as offset deltas. The pack is never thin.
pub(crate) fn write(
    repo: &gix::Repository,
    ids: Vec<gix::ObjectId>,
    ofs_delta: bool,
    out: &mut dyn Write,
    progress: &mut dyn gix::DynNestedProgress,
    should_interrupt: &AtomicBool,
) -> Result<(), Error> {
    // Pack generation needs an object store it can share across threads. The repository's own
    // store cannot be converted into one while the repository still refers to it, so a second
    // store is opened on the same objects directory. Replacements are not applied when packing.
    let store = gix::odb::Store::at_opts(
        repo.common_dir().join("objects"),
        repo.object_hash(),
        &mut std::iter::empty(),
        Default::default(),
    )
    .map_err(Error::Io)?;
    let mut handle = std::sync::Arc::new(store).to_cache_arc();
    handle.prevent_pack_unload();
    handle.ignore_replacements = true;

    let counting = progress.add_child("counting objects".into());
    let (mut counts, _) = output::count::objects(
        handle.clone(),
        Box::new(ids.into_iter().map(Ok)),
        &counting,
        &|| should_interrupt.load(Ordering::Relaxed),
        output::count::objects::Options {
            thread_limit: None,
            chunk_size: 10,
            input_object_expansion: output::count::objects::ObjectExpansion::AsIs,
        },
    )
    .map_err(|err| Error::Pack(err.into()))?;
    if !ofs_delta {
        for count in &mut counts {
            count.entry_pack_location = output::count::PackLocation::LookedUp(None);
        }
    }

    let num_entries = counts.len();
    let mut entries = gix::parallel::InOrderIter::from(
        output::entry::iter_from_counts(
            counts,
            handle,
            Box::new(progress.add_child("creating entries".into())),
            output::entry::iter_from_counts::Options {
                thread_limit: None,
                mode: output::entry::iter_from_counts::Mode::PackCopyAndBaseObjects,
                allow_thin_pack: false,
                chunk_size: 10,
                version: gix_pack::data::Version::V2,
                compression: Default::default(),
            },
        )
        .map_err(|err| Error::Pack(err.into()))?,
    );

    let mut bytes = output::bytes::FromEntriesIter::new(
        entries.by_ref(),
        out,
        u32::try_from(num_entries)
            .map_err(|_| Error::Unsupported("packs with more than u32::MAX objects".into()))?,
        gix_pack::data::Version::V2,
        repo.object_hash(),
    );
    for written in bytes.by_ref() {
        written.map_err(|err| Error::Pack(err.into()))?;
    }
    entries
        .inner
        .finalize()
        .map_err(|err| Error::Pack(err.into()))?;
    Ok(())
}

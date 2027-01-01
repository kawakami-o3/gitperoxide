//! Listing the remote's refs and receiving objects, through gix-protocol.

use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use gix::ObjectId;
use gix::bstr::BString;
use gix::negotiate::Algorithm;
use gix::protocol::fetch::negotiate;
use gix::protocol::fetch::{Arguments, Context, Negotiate, Options, Response, Shallow, Tags};
use gix::protocol::transport::Protocol;
use gix::protocol::transport::client::Capabilities;

use super::map::RemoteRef;
use super::{Depth, Error};
use crate::connection::Connection;
use crate::redact;
use crate::shallow::{Boundary, Cut};

fn agent() -> (&'static str, Option<String>) {
    (
        "agent",
        Some(concat!("gitperoxide/", env!("CARGO_PKG_VERSION")).into()),
    )
}

/// What the remote listed.
pub(crate) struct Listed {
    pub(crate) refs: Vec<RemoteRef>,
    /// What `HEAD` points to, if that does not exist, as in an empty repository. Only protocol v2
    /// tells.
    pub(crate) unborn_head: Option<BString>,
}

/// The remote's refs. Protocol v2 asks for those below `prefixes`; before it, the remote listed
/// them all already.
pub(crate) fn list_refs(
    connection: &mut Connection,
    prefixes: Vec<BString>,
    progress: &mut dyn gix::DynNestedProgress,
) -> Result<Listed, Error> {
    let refs = match connection.handshake.refs.take() {
        Some(refs) => refs,
        None => {
            let mut wanted = gix::protocol::ls_refs::RefPrefixes::new();
            wanted.extend(prefixes);
            gix::protocol::LsRefsCommand::new(
                Some(wanted),
                &connection.handshake.capabilities,
                agent(),
            )
            .invoke_blocking(
                &mut connection.transport,
                &mut progress.add_child("list refs".into()),
                false,
            )
            .map_err(transport_error)?
        }
    };
    let unborn_head = refs.iter().find_map(|entry| match entry {
        gix::protocol::handshake::Ref::Unborn {
            full_ref_name,
            target,
        } if full_ref_name == "HEAD" => Some(target.clone()),
        _ => None,
    });
    Ok(Listed {
        refs: refs.into_iter().filter_map(RemoteRef::new).collect(),
        unborn_head,
    })
}

fn transport_error(err: gix::Error) -> Error {
    if err.is_unauthenticated() {
        Error::Authentication(redact::error(err))
    } else {
        Error::Transport(redact::error(err))
    }
}

/// What to ask the remote for, and what to tell it about the local repository.
pub(crate) struct Request<'a> {
    pub(crate) wants: Vec<ObjectId>,
    /// Commits that both sides have.
    pub(crate) common: Vec<ObjectId>,
    /// Commits to start from when telling the remote what is there.
    pub(crate) tips: Vec<ObjectId>,
    /// Ask for annotated tags that point to what is sent.
    pub(crate) include_tag: bool,
    pub(crate) algorithm: Algorithm,
    /// Where the local history ends in a shallow repository.
    pub(crate) boundary: &'a Boundary,
    /// How much history to ask for, and the file that gix changes the boundary in.
    pub(crate) depth: Option<(Depth, &'a Path)>,
}

/// The most commits to ask for. git's remotes take this for all there are.
const ALL: u32 = i32::MAX as u32;

/// The most commits to ask for in addition. git's remotes add the present depth to this, in 32 bits
/// with a sign.
const MOST_MORE: u32 = 1 << 30;

/// Fail if the remote cannot limit the history to `depth`.
pub(crate) fn check_depth(connection: &Connection, depth: Depth) -> Result<(), Error> {
    let handshake = &connection.handshake;
    let capabilities = &handshake.capabilities;
    let supported = match handshake.server_protocol_version {
        Protocol::V2 => capabilities
            .capability("fetch")
            .and_then(|fetch| fetch.supports("shallow"))
            .unwrap_or_default(),
        Protocol::V0 | Protocol::V1 => {
            let relative = matches!(depth, Depth::Deepen(_));
            capabilities.contains("shallow")
                && (!relative || capabilities.contains(DEEPEN_RELATIVE))
        }
    };
    if supported {
        Ok(())
    } else {
        Err(Error::Unsupported(
            "a depth, as the remote does not offer it".into(),
        ))
    }
}

/// With this capability of protocol v0 and v1, a depth counts from the present boundary.
const DEEPEN_RELATIVE: &str = "deepen-relative";

/// Tell the remote to count as `depth` says, and give what to ask for.
fn prepare_depth(handshake: &mut gix::protocol::Handshake, depth: Depth) -> Result<Shallow, Error> {
    let at_remote = |commits: NonZeroU32, most: u32| {
        let most = NonZeroU32::new(most).expect("not zero");
        Shallow::DepthAtRemote(commits.min(most))
    };
    // The answer has all of the boundary that is needed.
    handshake.v1_shallow_updates = None;
    let v2 = handshake.server_protocol_version == Protocol::V2;
    if let Depth::Deepen(commits) = depth {
        return Ok(if v2 {
            Shallow::Deepen(commits.get().min(MOST_MORE))
        } else {
            // gix would ask in the way of protocol v2. It is the capability that matters here.
            at_remote(commits, MOST_MORE)
        });
    }
    if !v2 {
        // gix sends back every capability that it knows.
        let mut kept = vec![0];
        for capability in handshake.capabilities.iter() {
            if capability.name() != DEEPEN_RELATIVE {
                kept.extend_from_slice(capability.name());
                if let Some(value) = capability.value() {
                    kept.push(b'=');
                    kept.extend_from_slice(value);
                }
                kept.push(b' ');
            }
        }
        kept.pop();
        (handshake.capabilities, _) =
            Capabilities::from_bytes(&kept).map_err(|err| Error::Protocol(err.to_string()))?;
    }
    Ok(match depth {
        Depth::Commits(commits) => at_remote(commits, ALL),
        _ => Shallow::undo(),
    })
}

/// Keeps a received pack from being removed until refs point to it. Dropping this ends that.
#[derive(Default)]
pub(crate) struct Keep(Option<PathBuf>);

impl Drop for Keep {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Receive what `request` asks for into the object database of `repo`.
pub(crate) fn receive(
    repo: &gix::Repository,
    connection: &mut Connection,
    request: &Request<'_>,
    progress: &mut dyn gix::DynNestedProgress,
    should_interrupt: &AtomicBool,
) -> Result<Keep, Error> {
    let pack_dir = repo.objects.store_ref().path().join("pack");
    std::fs::create_dir_all(&pack_dir).map_err(|err| Error::Pack(err.into()))?;
    let boundary = request.boundary;
    // The commit-graph has the history past the boundary. The remote must not be told of that: it
    // would take all that it leads to as there.
    let commit_graph = if boundary.is_empty() {
        repo.commit_graph_if_enabled().ok().flatten()
    } else {
        // Before protocol v2, a shallow remote tells its boundary whatever is fetched, and gix
        // would refuse that even after a fetch that took the boundary over. Whether the history
        // that is received ends at the local boundary is checked afterwards.
        connection.handshake.v1_shallow_updates = None;
        None
    };
    let (shallow, shallow_file) = match request.depth {
        Some((depth, file)) => (
            prepare_depth(&mut connection.handshake, depth)?,
            file.to_owned(),
        ),
        None => (
            Shallow::NoChange,
            repo.shallow_file()
                .map_err(|err| Error::Objects(err.into()))?,
        ),
    };
    let mut graph = gix::negotiate::Graph::new(Cut { repo, boundary }, commit_graph.as_ref());
    let mut negotiation = Negotiation {
        request,
        graph: &mut graph,
        negotiator: request.algorithm.into_negotiator(),
        is_done: false,
        sent_no_pack: false,
    };
    let mut keep = Keep::default();
    let mut pack_error = None;
    let received = gix::protocol::fetch(
        &mut negotiation,
        |reader, progress, should_interrupt| {
            let written = gix::odb::pack::Bundle::write_to_directory(
                reader,
                Some(&pack_dir),
                progress,
                should_interrupt,
                // A thin pack leaves out objects that are there already.
                Some(Box::new(repo.objects.clone())),
                repo.object_hash(),
                gix::odb::pack::bundle::write::Options {
                    thread_limit: None,
                    index_version: Default::default(),
                    iteration_mode: gix::odb::pack::data::input::Mode::Verify,
                    alloc_limit_bytes: None,
                    compression: Default::default(),
                    shared_repository_permissions: Default::default(),
                },
            );
            match written {
                Ok(written) => {
                    keep = Keep(written.keep_path);
                    // Read what follows the pack, so that the connection can be used again.
                    Ok(true)
                }
                Err(err) => {
                    pack_error = Some(err);
                    Err(gix::error::message("the pack could not be written").validation_error())
                }
            }
        },
        progress.add_child("fetch".into()),
        should_interrupt,
        Context {
            handshake: &mut connection.handshake,
            transport: &mut connection.transport,
            user_agent: agent(),
            trace_packetlines: false,
        },
        Options {
            shallow_file,
            shared_repository_permissions: Default::default(),
            shallow: &shallow,
            // `include-tag` is asked for below, as gix fails if the remote does not offer it.
            tags: Tags::None,
            reject_shallow_remote: true,
        },
    );
    match received {
        Ok(_) => Ok(keep),
        Err(_) if should_interrupt.load(Ordering::Relaxed) => Err(Error::Interrupted),
        Err(_) if negotiation.sent_no_pack => {
            Err(Error::Protocol("the remote did not send a pack".into()))
        }
        Err(err) => Err(match pack_error {
            Some(err) => Error::Pack(redact::error(err)),
            None => transport_error(err),
        }),
    }
}

struct Negotiation<'a, 'graph, 'cache> {
    request: &'a Request<'a>,
    graph: &'a mut gix::negotiate::Graph<'graph, 'cache>,
    negotiator: Box<dyn gix::negotiate::Negotiator>,
    /// Whether the remote was told that nothing more comes, which it has to answer with a pack.
    is_done: bool,
    /// Whether it did not.
    sent_no_pack: bool,
}

impl Negotiate for Negotiation<'_, '_, '_> {
    fn mark_complete_and_common_ref(&mut self) -> gix::Result<negotiate::Action> {
        // gix's own function only looks at whether objects exist, so that it fetches nothing
        // where what they lead to is missing, and fails on a local ref whose object is missing.
        for id in &self.request.common {
            self.negotiator.known_common(*id, self.graph)?;
        }
        for id in &self.request.tips {
            self.negotiator.add_tip(*id, self.graph)?;
        }
        Ok(negotiate::Action::MustNegotiate {
            remote_ref_target_known: Vec::new(),
        })
    }

    fn add_wants(&mut self, arguments: &mut Arguments, _known: &[bool]) -> bool {
        if self.request.include_tag && arguments.can_use_include_tag() {
            arguments.use_include_tag();
        }
        for id in &self.request.wants {
            arguments.want(id);
        }
        !self.request.wants.is_empty()
    }

    fn one_round(
        &mut self,
        state: &mut negotiate::one_round::State,
        arguments: &mut Arguments,
        previous_response: Option<&Response>,
    ) -> gix::Result<(negotiate::Round, bool)> {
        if self.is_done {
            // gix would ask again and again.
            self.sent_no_pack = true;
            return Err(gix::error::message("there is no pack").validation_error());
        }
        let (round, is_done) = negotiate::one_round(
            &mut *self.negotiator,
            self.graph,
            state,
            arguments,
            previous_response,
        )?;
        self.is_done = is_done;
        Ok((round, is_done))
    }
}

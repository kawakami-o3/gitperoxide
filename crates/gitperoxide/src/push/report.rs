//! Reading the remote's report-status (or report-status-v2) response.

use std::cell::RefCell;
use std::io::Read;
use std::rc::Rc;

use gix::bstr::{BString, ByteSlice};
use gix::protocol::transport::client::blocking_io::ExtendedBufRead;
use gix::protocol::transport::packetline::PacketLineRef;
use gix::protocol::transport::packetline::read::ProgressAction;

use super::Error;

/// The parsed report.
pub(crate) struct Report {
    /// `Ok` if the remote unpacked the pack, otherwise its message.
    pub unpack: Result<(), String>,
    /// For each ref the remote reported, `Ok` or the reason it refused the update.
    pub refs: Vec<(BString, Result<(), String>)>,
}

/// Read the report from `response`.
///
/// With `side_band`, the report arrives in band 1 as packet lines of its own, progress in band 2
/// and a fatal error in band 3.
pub(crate) fn read<'a>(
    response: &mut Box<dyn ExtendedBufRead<'a> + Unpin + 'a>,
    side_band: bool,
    progress: &mut dyn gix::DynNestedProgress,
) -> Result<Report, Error> {
    let lines = if side_band {
        let messages: Rc<RefCell<Vec<(bool, String)>>> = Rc::default();
        let sink = Rc::clone(&messages);
        response.set_progress_handler(Some(Box::new(move |is_error, text| {
            sink.borrow_mut()
                .push((is_error, text.to_str_lossy().trim_end().to_owned()));
            ProgressAction::Continue(())
        })));
        let mut band1 = Vec::new();
        let read = response.read_to_end(&mut band1);
        response.set_progress_handler(None);
        let messages = Rc::try_unwrap(messages)
            .map(RefCell::into_inner)
            .unwrap_or_default();
        for (is_error, text) in &messages {
            if !is_error && !text.is_empty() {
                progress.info(format!("remote: {text}"));
            }
        }
        if let Some((_, text)) = messages.iter().find(|(is_error, _)| *is_error) {
            return Err(Error::Remote(text.clone()));
        }
        read.map_err(Error::Io)?;
        split_packet_lines(&band1)?
    } else {
        let mut lines = Vec::new();
        while let Some(line) = response.readline() {
            let line = line
                .map_err(Error::Io)?
                .map_err(|err| Error::Protocol(format!("invalid packet line: {err}")))?;
            match line {
                PacketLineRef::Data(data) => lines.push(BString::from(data)),
                _ => break,
            }
        }
        lines
    };
    parse(lines)
}

/// Split `data` into the payloads of the packet lines it contains, stopping at a flush packet.
fn split_packet_lines(mut data: &[u8]) -> Result<Vec<BString>, Error> {
    let mut lines = Vec::new();
    while !data.is_empty() {
        let (len, rest) = data
            .split_at_checked(4)
            .ok_or_else(|| Error::Protocol("truncated packet line in report".into()))?;
        let len = std::str::from_utf8(len)
            .ok()
            .and_then(|len| usize::from_str_radix(len, 16).ok())
            .ok_or_else(|| Error::Protocol("invalid packet line length in report".into()))?;
        if len == 0 {
            break;
        }
        let payload_len = len
            .checked_sub(4)
            .ok_or_else(|| Error::Protocol("invalid packet line length in report".into()))?;
        let (payload, rest) = rest
            .split_at_checked(payload_len)
            .ok_or_else(|| Error::Protocol("truncated packet line in report".into()))?;
        lines.push(BString::from(payload));
        data = rest;
    }
    Ok(lines)
}

/// Parse the lines of a report-status or report-status-v2 response.
fn parse(lines: Vec<BString>) -> Result<Report, Error> {
    let mut lines = lines.into_iter().map(|mut line| {
        if line.last() == Some(&b'\n') {
            line.pop();
        }
        line
    });
    let unpack = match lines.next() {
        Some(line) => match line.strip_prefix(b"unpack ") {
            Some(b"ok") => Ok(()),
            Some(message) => Err(message.to_str_lossy().into_owned()),
            None => {
                return Err(Error::Protocol(format!(
                    "expected an 'unpack' line, got {line:?}"
                )));
            }
        },
        None => return Err(Error::Protocol("the remote sent an empty report".into())),
    };
    let mut refs = Vec::new();
    for line in lines {
        if let Some(name) = line.strip_prefix(b"ok ") {
            refs.push((BString::from(name), Ok(())));
        } else if let Some(rest) = line.strip_prefix(b"ng ") {
            let (name, reason) = match rest.find_byte(b' ') {
                Some(pos) => (&rest[..pos], rest[pos + 1..].to_str_lossy().into_owned()),
                None => (rest, String::new()),
            };
            refs.push((BString::from(name), Err(reason)));
        } else if line.starts_with(b"option ") {
            // report-status-v2 details of the preceding ref; not used yet.
        } else {
            return Err(Error::Protocol(format!("unexpected report line {line:?}")));
        }
    }
    Ok(Report { unpack, refs })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ok_ng_and_options() {
        let report = parse(vec![
            "unpack ok\n".into(),
            "ok refs/heads/main\n".into(),
            "option refname refs/heads/main".into(),
            "ng refs/heads/other pre-receive hook declined\n".into(),
        ])
        .unwrap();
        assert_eq!(report.unpack, Ok(()));
        assert_eq!(
            report.refs,
            vec![
                ("refs/heads/main".into(), Ok(())),
                (
                    "refs/heads/other".into(),
                    Err("pre-receive hook declined".to_owned())
                ),
            ]
        );
    }

    #[test]
    fn reports_unpack_failure() {
        let report = parse(vec!["unpack index-pack abnormal exit\n".into()]).unwrap();
        assert_eq!(report.unpack, Err("index-pack abnormal exit".to_owned()));
    }

    #[test]
    fn splits_nested_packet_lines() {
        let lines = split_packet_lines(b"000eunpack ok\n0017ok refs/heads/main\n0000").unwrap();
        assert_eq!(
            lines,
            vec![BString::from("unpack ok\n"), "ok refs/heads/main\n".into()]
        );
    }

    #[test]
    fn rejects_truncated_packet_lines() {
        assert!(split_packet_lines(b"0010unpack").is_err());
        assert!(split_packet_lines(b"00").is_err());
    }
}

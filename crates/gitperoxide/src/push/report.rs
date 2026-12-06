//! Reading the remote's report-status (or report-status-v2) response.

use gix::bstr::{BString, ByteSlice};
use gix::protocol::transport::client::blocking_io::ExtendedBufRead;
use gix::protocol::transport::packetline::{BandRef, PacketLineRef};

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
/// With `side_band`, the report arrives in band 1 as packet lines of its own, messages in band 2
/// and a fatal error in band 3. Messages are passed to `progress` line by line, as git shows them.
pub(crate) fn read<'a>(
    response: &mut Box<dyn ExtendedBufRead<'a> + Unpin + 'a>,
    side_band: bool,
    progress: &mut dyn gix::DynNestedProgress,
) -> Result<Report, Error> {
    let lines = if side_band {
        // The bands are separated here rather than by gix's progress handler, which removes a
        // trailing newline from each packet, so lines split across packets could not be joined.
        let mut band1 = Vec::new();
        let mut messages = Messages::default();
        let mut fatal = None;
        while let Some(line) = response.readline() {
            let line = line
                .map_err(Error::Io)?
                .map_err(|err| Error::Protocol(format!("invalid packet line: {err}")))?;
            let PacketLineRef::Data(_) = line else {
                break;
            };
            match line
                .decode_band()
                .map_err(|err| Error::Protocol(format!("invalid side-band packet: {err}")))?
            {
                BandRef::Data(data) => band1.extend_from_slice(data),
                BandRef::Progress(data) => messages.push(data, progress),
                BandRef::Error(data) => {
                    fatal = Some(data.to_str_lossy().trim_end().to_owned());
                    break;
                }
            }
        }
        messages.finish(progress);
        if let Some(text) = fatal {
            return Err(Error::Remote(text));
        }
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

/// The remote's messages, split into lines across packets.
#[derive(Default)]
struct Messages {
    /// The start of a line whose end has not arrived yet.
    partial: Vec<u8>,
}

impl Messages {
    /// Add `data` from band 2, passing each completed line to `progress`.
    fn push(&mut self, data: &[u8], progress: &mut dyn gix::DynNestedProgress) {
        for &byte in data {
            if byte == b'\n' || byte == b'\r' {
                Self::emit(&self.partial, progress);
                self.partial.clear();
            } else {
                self.partial.push(byte);
            }
        }
    }

    /// Pass the last line to `progress` if it did not end with a newline.
    fn finish(self, progress: &mut dyn gix::DynNestedProgress) {
        if !self.partial.is_empty() {
            Self::emit(&self.partial, progress);
        }
    }

    fn emit(line: &[u8], progress: &mut dyn gix::DynNestedProgress) {
        progress.info(format!("remote: {}", line.to_str_lossy().trim_end()));
    }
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
            // report-status-v2 details of the preceding ref, which gitperoxide does not use.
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

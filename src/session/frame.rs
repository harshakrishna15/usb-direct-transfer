//! Length-prefixed control messages and bounded transfer receipts.
use crate::{
    stream::read_array,
    transfer::{Manifest, OfferPreview, Summary},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};

const PREFIX_LEN: usize = size_of::<u32>();
const MAX_FRAME: usize = 16 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
pub(super) enum Frame<Batch = Manifest, Report = Summary> {
    Idle,
    Preview(OfferPreview),
    Offer(Batch),
    Waiting,
    SaveFolder(String),
    Accept,
    AcceptDeflate1M,
    AcceptReuse1M,
    AcceptPrehashed,
    Decline,
    Receipt(Report),
    ReceiptConfirmed,
}

struct FrameBuffer(Vec<u8>);

impl Write for FrameBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_FRAME + PREFIX_LEN - self.0.len() {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                "Transfer metadata exceeds the 16 MiB batch limit. Try a smaller batch.",
            ));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(super) fn encode_frame(frame: impl Serialize) -> Result<Vec<u8>> {
    let mut encoded = FrameBuffer(vec![0; PREFIX_LEN]);
    serde_json::to_writer(&mut encoded, &frame)?;
    let size = (encoded.0.len() - PREFIX_LEN) as u32;
    encoded.0[..PREFIX_LEN].copy_from_slice(&size.to_be_bytes());
    Ok(encoded.0)
}

pub(super) fn frame_too_large(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<serde_json::Error>()
        .and_then(serde_json::Error::io_error_kind)
        == Some(io::ErrorKind::FileTooLarge)
}

pub(super) fn write_frame(stream: &mut impl Write, frame: Frame) -> Result<()> {
    stream.write_all(&encode_frame(frame)?)?;
    stream.flush()?;
    Ok(())
}

pub(super) fn write_receipt(stream: &mut impl Write, summary: &Summary) -> Result<()> {
    let encoded = match encode_frame(Frame::<Manifest, _>::Receipt(summary)) {
        Err(error) if frame_too_large(&error) => {
            let renamed = receipt_excerpt(&summary.renamed);
            let skipped = receipt_excerpt(&summary.skipped);
            encode_frame(Frame::<Manifest>::Receipt(Summary {
                additional_renamed: summary.renamed.len() - renamed.len(),
                additional_skipped: summary.skipped.len() - skipped.len(),
                reused_bytes: summary.reused_bytes,
                renamed,
                skipped,
            }))
        }
        result => result,
    }?;
    stream.write_all(&encoded)?;
    stream.flush()?;
    Ok(())
}

fn receipt_excerpt(details: &[String]) -> Vec<String> {
    // Split the frame budget between the two lists. Allow up to six bytes
    // of JSON escaping per byte of text, plus quotes and a comma per item.
    let mut remaining = (MAX_FRAME - 1024) / 2;
    details
        .iter()
        .filter(|line| {
            let size = line.len().saturating_mul(6).saturating_add(3);
            if let Some(left) = remaining.checked_sub(size) {
                remaining = left;
                true
            } else {
                false
            }
        })
        .cloned()
        .collect()
}

pub(super) fn read_frame(stream: &mut impl Read) -> Result<Frame> {
    let prefix =
        read_array(stream).context("Cable session ended or the peer stopped responding")?;
    let size = u32::from_be_bytes(prefix) as usize;
    ensure!(
        (1..=MAX_FRAME).contains(&size),
        "Invalid transfer frame size"
    );
    let mut payload = vec![0; size];
    stream.read_exact(&mut payload)?;
    serde_json::from_slice(&payload).context("Invalid transfer frame")
}

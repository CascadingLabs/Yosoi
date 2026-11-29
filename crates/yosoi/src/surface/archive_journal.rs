//! Durable Surface checkpoint prefix and incremental journal.
use super::{Archive, ArchivedSource, Observation, OperationReceipt, Outcome, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    path::Path,
    sync::Arc,
};

const NAME: &str = "surface-journal.log";
const MAX_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Clone, Debug)]
pub(in crate::surface) struct Journal {
    operations: usize,
    observations: usize,
    sources: usize,
    bytes: u64,
    file: Arc<File>,
}

#[derive(Serialize)]
struct Frame<'a> {
    id: &'a str,
    start: usize,
    operations: &'a [OperationReceipt],
    observations: &'a [Observation],
    sources: Vec<ArchivedSource>,
    complete: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredFrame {
    id: String,
    start: usize,
    operations: Vec<OperationReceipt>,
    observations: Vec<Observation>,
    sources: Vec<ArchivedSource>,
    complete: bool,
}

impl Journal {
    pub(super) fn create(output: &Path, base: &Outcome) -> Result<Self> {
        let file = OpenOptions::new()
            .append(true)
            .create_new(true)
            .open(output.join(NAME))?;
        file.sync_all()?;
        File::open(output)?.sync_all()?;
        Ok(Self {
            operations: base.record.operations().len(),
            observations: base.record.observations().len(),
            sources: base.sources.len(),
            bytes: 0,
            file: Arc::new(file),
        })
    }

    pub(super) fn append(&mut self, outcome: &Outcome) -> Result<()> {
        let operations = tail(outcome.record.operations(), self.operations)?;
        let observations = tail(outcome.record.observations(), self.observations)?;
        let sources = tail(&outcome.sources, self.sources)?
            .iter()
            .cloned()
            .map(|mut source| {
                if source.document_archive.is_some() || source.file_archive.is_some() {
                    source.content_base64 = None;
                }
                source
            })
            .collect();
        let payload = serde_json::to_vec(&Frame {
            id: outcome.record.id(),
            start: self.operations,
            operations,
            observations,
            sources,
            complete: outcome.complete,
        })?;
        let mut encoded = format!("{:x}\t", Sha256::digest(&payload)).into_bytes();
        encoded.extend(payload);
        encoded.push(b'\n');
        let next = self
            .bytes
            .checked_add(u64::try_from(encoded.len())?)
            .filter(|size| *size <= MAX_BYTES)
            .ok_or_else(|| io::Error::other("Surface journal byte limit exhausted"))?;
        let mut file = self.file.as_ref();
        file.write_all(&encoded)?;
        file.sync_data()?;
        self.operations = outcome.record.operations().len();
        self.observations = outcome.record.observations().len();
        self.sources = outcome.sources.len();
        self.bytes = next;
        Ok(())
    }
}

pub(super) async fn recover(archive: &Archive, output: &Path, outcome: &mut Outcome) -> Result<()> {
    let mut reader = BufReader::new(File::open(output.join(NAME))?).take(MAX_BYTES + 1);
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        if reader.limit() == 0 {
            return Err(io::Error::other("Surface journal exceeds byte limit").into());
        }
        let Some(frame) = line.strip_suffix(b"\n") else {
            break;
        };
        let separator = frame
            .iter()
            .position(|byte| *byte == b'\t')
            .ok_or_else(|| io::Error::other("Surface journal frame digest missing"))?;
        let (digest, payload) = frame
            .split_at_checked(separator)
            .ok_or_else(|| io::Error::other("Surface journal frame digest boundary invalid"))?;
        let payload = payload
            .strip_prefix(b"\t")
            .ok_or_else(|| io::Error::other("Surface journal frame digest separator missing"))?;
        if digest != format!("{:x}", Sha256::digest(payload)).as_bytes() {
            return Err(io::Error::other("Surface journal frame digest mismatch").into());
        }
        let frame: StoredFrame = serde_json::from_slice(payload)?;
        if outcome.sealed
            || frame.id != outcome.record.id()
            || frame.start != outcome.record.operations().len()
        {
            return Err(io::Error::other(
                "Surface journal frame is out of order or from another run",
            )
            .into());
        }
        if outcome.sources.len().saturating_add(frame.sources.len()) > outcome.limits.observations
            || outcome
                .record
                .operations()
                .len()
                .saturating_add(frame.operations.len())
                > outcome.limits.operations
        {
            return Err(io::Error::other("Surface journal outcome exceeds item limits").into());
        }
        for observation in frame.observations {
            outcome.record.push_observation(observation)?;
        }
        for operation in frame.operations {
            outcome.record.push_operation(operation)?;
        }
        outcome.sources.extend(frame.sources);
        outcome.complete &= frame.complete;
    }
    archive.hydrate_surface_checkpoint(outcome).await?;
    Ok(())
}

fn tail<T>(items: &[T], offset: usize) -> Result<&[T]> {
    items
        .get(offset..)
        .ok_or_else(|| io::Error::other("Surface journal cursor exceeded outcome").into())
}

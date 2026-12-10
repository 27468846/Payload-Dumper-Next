use std::{
    fs::File,
    io::{Read as _, Seek as _, SeekFrom},
    os::unix::fs::FileExt,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use sha2::{Digest as _, Sha256};

use crate::{
    engine::part_manifest::{self, UpdateInfo},
    helper::errors::{AppError, AppResult},
    payload::{PayloadDumper, header::PayloadHeader},
};

/// Upper bound of decoding threads used for a single partition.
const MAX_WORKERS: usize = 8;
const MIN_BYTES_PER_WORKER: u64 = 8 * 1024 * 1024;

#[derive(Clone, Copy)]
struct Span {
    start_block: u64,
    num_blocks: u64,
}

struct Job {
    data: Vec<u8>,
    spans: Vec<Span>,
}

impl PayloadDumper {
    /// Number of decoding threads used per partition (set by the JNI layer).
    pub fn set_workers(&mut self, workers: usize) {
        self.workers = workers.clamp(1, MAX_WORKERS);
    }

    #[allow(unused)]
    pub async fn dump<F>(
        &mut self,
        partition: UpdateInfo,
        block_size: u64,
        out_path: &PathBuf,
        header: PayloadHeader,
        verify: bool,
        on_progress: Option<F>,
    ) -> AppResult<()>
    where
        F: Fn(usize) -> bool,
    {
        let out = File::create(out_path)?;
        if let Some(info) = &partition.new_partition_info {
            if let Some(size) = info.size {
                if size > 0 {
                    // Sparse pre-allocation keeps the final size correct even when the
                    // trailing operations only cover part of the partition.
                    out.set_len(size)?;
                }
            }
        }

        let ops = partition.operations.clone();
        if ops.is_empty() {
            return Err(AppError::Other("Partition has no operations".into()));
        }

        let positioned = ops
            .iter()
            .any(|op| op.dst_extents.iter().any(|e| e.start_block.is_some()));

        if positioned {
            self.dump_positioned(&partition, &ops, block_size, &out, header, verify, on_progress)
        } else {
            self.dump_sequential(&partition, &ops, block_size, &out, header, verify, on_progress)
        }
    }

    fn read_op_data(
        &mut self,
        op: &part_manifest::Operation,
        header: PayloadHeader,
        buf: &mut Vec<u8>,
    ) -> AppResult<()> {
        let offset = op.data_offset() + header.data_offset();
        let len = op.data_length() as usize;
        buf.clear();
        buf.resize(len, 0);
        if len == 0 {
            return Ok(());
        }
        self.reader.seek(SeekFrom::Start(offset))?;
        // Short reads must never truncate an operation body.
        self.reader.read_exact(buf)?;
        Ok(())
    }

    fn spans_of(op: &part_manifest::Operation) -> AppResult<(Vec<Span>, u64, bool)> {
        let mut spans = Vec::with_capacity(op.dst_extents.len());
        let mut total: u64 = 0;
        let mut complete = true;
        for e in op.dst_extents.iter() {
            let num_blocks = e.num_blocks.ok_or_else(|| {
                AppError::Other("Number of blocks not found in destination extent".into())
            })?;
            let start_block = match e.start_block {
                Some(v) => v,
                None => {
                    complete = false;
                    0
                }
            };
            spans.push(Span {
                start_block,
                num_blocks,
            });
            total += num_blocks;
        }
        Ok((spans, total, complete))
    }

    fn dump_positioned<F>(
        &mut self,
        partition: &UpdateInfo,
        ops: &[part_manifest::Operation],
        block_size: u64,
        out: &File,
        header: PayloadHeader,
        verify: bool,
        on_progress: Option<F>,
    ) -> AppResult<()>
    where
        F: Fn(usize) -> bool,
    {
        let total_ops = ops.len();
        let decoded_bytes: u64 = partition
            .new_partition_info
            .as_ref()
            .and_then(|i| i.size)
            .unwrap_or(0);

        let mut workers = self.workers.min(total_ops.max(1));
        if decoded_bytes > 0 {
            let budget = (decoded_bytes / MIN_BYTES_PER_WORKER).max(1) as usize;
            workers = workers.min(budget).max(1);
        }

        let completed = Arc::new(AtomicUsize::new(0));
        let abort = Arc::new(AtomicBool::new(false));
        let failure: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

        let (tx, rx) = mpsc::sync_channel::<Job>(workers * 2);

        thread::scope(|scope| -> AppResult<()> {
            let rx = Arc::new(Mutex::new(rx));

            for _ in 0..workers {
                let rx = Arc::clone(&rx);
                let completed = Arc::clone(&completed);
                let abort = Arc::clone(&abort);
                let failure = Arc::clone(&failure);
                scope.spawn(move || loop {
                    if abort.load(Ordering::Relaxed) {
                        return;
                    }
                    let job = {
                        let guard = match rx.lock() {
                            Ok(g) => g,
                            Err(_) => return,
                        };
                        match guard.recv() {
                            Ok(job) => job,
                            Err(_) => return,
                        }
                    };
                    if let Err(e) = write_job(out, block_size, &job) {
                        if let Ok(mut slot) = failure.lock() {
                            if slot.is_none() {
                                *slot = Some(e.to_string());
                            }
                        }
                        abort.store(true, Ordering::Relaxed);
                        return;
                    }
                    completed.fetch_add(1, Ordering::Relaxed);
                });
            }

            let mut scratch: Vec<u8> = Vec::new();

            // Producer: read + decompress on the calling thread, hand finished
            // buffer to the pool so decoding and writing overlap.
            let mut produce = || -> AppResult<()> {
                for op in ops.iter() {
                    if abort.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    self.read_op_data(op, header, &mut scratch)?;

                    if verify && !op.sha_hash.is_empty() {
                        let got = hex::encode(Sha256::digest(&scratch));
                        if got != op.sha_hash {
                            return Err(AppError::Other("Operation data hash mismatch".into()));
                        }
                    }

                    let (spans, total_blocks, complete) = Self::spans_of(op)?;
                    if !complete {
                        return Err(AppError::Other("Incomplete dst extent".into()));
                    }
                    let expected = total_blocks * block_size;
                    let data = decode(op, &scratch, expected)?;
                    if data.len() as u64 != expected {
                        return Err(AppError::Other(format!(
                            "Mismatched data size: {} bytes decoded, {} bytes expected",
                            data.len(),
                            expected
                        )));
                    }

                    if tx.send(Job { data, spans }).is_err() {
                        return Ok(());
                    }
                }
                Ok(())
            };

            let produced = produce();
            drop(tx);

            if produced.is_err() {
                abort.store(true, Ordering::Relaxed);
            }

            let mut cancelled = false;
            if produced.is_ok() {
                while !abort.load(Ordering::Relaxed)
                    && completed.load(Ordering::Relaxed) < total_ops
                {
                    if let Some(ref cb) = on_progress {
                        let done = completed.load(Ordering::Relaxed);
                        if !cb((done as f64 / total_ops as f64 * 100.0) as usize) {
                            cancelled = true;
                            abort.store(true, Ordering::Relaxed);
                            break;
                        }
                    }
                    thread::sleep(Duration::from_millis(80));
                }
            }

            if let Ok(slot) = failure.lock() {
                if let Some(e) = slot.as_ref() {
                    return Err(AppError::Other(e.clone()));
                }
            }
            if cancelled {
                return Err(AppError::Other("Cancelled by user".into()));
            }
            produced
        })
    }

    fn dump_sequential<F>(
        &mut self,
        partition: &UpdateInfo,
        ops: &[part_manifest::Operation],
        block_size: u64,
        out: &File,
        header: PayloadHeader,
        verify: bool,
        on_progress: Option<F>,
    ) -> AppResult<()>
    where
        F: Fn(usize) -> bool,
    {
        let total_ops = ops.len();
        let mut cursor: u64 = 0;
        let mut scratch: Vec<u8> = Vec::new();

        for (index, op) in ops.iter().enumerate() {
            self.read_op_data(op, header, &mut scratch)?;

            if verify && !op.sha_hash.is_empty() {
                let got = hex::encode(Sha256::digest(&scratch));
                if got != op.sha_hash {
                    return Err(AppError::Other("Operation data hash mismatch".into()));
                }
            }

            let (_spans, total_blocks, _) = Self::spans_of(op)?;
            let expected = total_blocks * block_size;
            let data = decode(op, &scratch, expected)?;
            if data.len() as u64 != expected {
                return Err(AppError::Other(format!(
                    "Mismatched data size: {} bytes decoded, {} bytes expected",
                    data.len(),
                    expected
                )));
            }

            out.write_all_at(&data, cursor)?;
            cursor += data.len() as u64;

            if let Some(ref cb) = on_progress {
                if !cb(((index + 1) as f64 / total_ops as f64 * 100.0) as usize) {
                    return Err(AppError::Other("Cancelled by user".into()));
                }
            }
        }

        if let Some(info) = &partition.new_partition_info {
            if let Some(size) = info.size {
                if size > 0 {
                    out.set_len(size.max(cursor))?;
                }
            }
        }

        Ok(())
    }
}

fn write_job(out: &File, block_size: u64, job: &Job) -> AppResult<()> {
    let mut pos: usize = 0;
    for span in job.spans.iter() {
        let len = (span.num_blocks * block_size) as usize;
        let end = pos + len;
        if end > job.data.len() {
            return Err(AppError::Other(
                "Destination extent overruns operation data".into(),
            ));
        }
        if len > 0 {
            out.write_all_at(&job.data[pos..end], span.start_block * block_size)?;
        }
        pos = end;
    }
    if pos != job.data.len() {
        return Err(AppError::Other(format!(
            "Operation produced {} bytes but extents cover {} bytes",
            job.data.len(),
            pos
        )));
    }
    Ok(())
}

fn decode(op: &part_manifest::Operation, raw: &[u8], capacity: u64) -> AppResult<Vec<u8>> {
    use part_manifest::operation::Type;

    let kind = Type::try_from(op.r#type)
        .map_err(|_| AppError::Other(format!("Unknown operation type: {}", op.r#type)))?;

    match kind {
        Type::Replace => {
            let mut out = Vec::with_capacity(raw.len());
            out.extend_from_slice(raw);
            Ok(out)
        }
        Type::ReplaceBz => {
            let decoder = bzip2::bufread::BzDecoder::new(raw);
            drain(decoder, capacity)
        }
        Type::ReplaceXz => {
            let decoder = liblzma::bufread::XzDecoder::new(raw);
            drain(decoder, capacity)
        }
        Type::ReplaceZstd => {
            let decoder = zstd::Decoder::new(raw)?;
            drain(decoder, capacity)
        }
        Type::Zero => Ok(vec![0u8; capacity as usize]),
        other => Err(AppError::Other(format!(
            "Unsupported operation type: {:?} (Is this an incremental payload?)",
            other
        ))),
    }
}

fn drain<R: Read>(reader: R, capacity: u64) -> AppResult<Vec<u8>> {
    let mut out = Vec::with_capacity(capacity as usize);
    let mut limited = reader.take(capacity.saturating_add(1));
    limited.read_to_end(&mut out)?;
    if out.len() as u64 > capacity {
        return Err(AppError::Other(
            "Decompressed size exceeds destination extents".into(),
        ));
    }
    Ok(out)
}
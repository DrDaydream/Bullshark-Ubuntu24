// Copyright(C) Facebook, Inc. and its affiliates.
use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{channel, Sender};
use tokio::sync::oneshot;

#[cfg(test)]
#[path = "tests/store_tests.rs"]
pub mod store_tests;

pub type StoreError = rocksdb::Error;
type StoreResult<T> = Result<T, StoreError>;

type Key = Vec<u8>;
type Value = Vec<u8>;
type ReadWaiters = HashMap<Key, VecDeque<oneshot::Sender<StoreResult<Value>>>>;

pub enum StoreCommand {
    Write(Key, Value),
    Read(Key, oneshot::Sender<StoreResult<Option<Value>>>),
    NotifyRead(Key, oneshot::Sender<StoreResult<Value>>),
}

#[derive(Clone)]
pub struct Store {
    channel: Sender<StoreCommand>,
}

const STORE_CHANNEL_CAPACITY: usize = 100;
const MAX_COALESCED_WRITES: usize = 64;

impl Store {
    /// Aligns RocksDB options, dedicated blocking store thread, and WriteBatch
    /// coalescing with Orca-B's worker store for a fair 180s throughput comparison.
    pub fn new(path: &str) -> StoreResult<Self> {
        let mut options = rocksdb::Options::default();
        options.create_if_missing(true);
        options.set_max_background_jobs(8);
        options.set_write_buffer_size(256 * 1024 * 1024);
        options.set_max_write_buffer_number(6);
        options.set_min_write_buffer_number_to_merge(2);
        options.set_level_zero_file_num_compaction_trigger(8);
        options.set_level_zero_slowdown_writes_trigger(64);
        options.set_level_zero_stop_writes_trigger(128);
        options.set_max_bytes_for_level_base(1024 * 1024 * 1024);
        options.set_target_file_size_base(256 * 1024 * 1024);
        options.set_level_compaction_dynamic_level_bytes(false);
        options.set_compression_type(rocksdb::DBCompressionType::Snappy);
        let db = rocksdb::DB::open(&options, path)?;
        let write_opts = rocksdb::WriteOptions::default();

        let mut obligations = ReadWaiters::new();
        let (tx, mut rx) = channel(STORE_CHANNEL_CAPACITY);
        std::thread::Builder::new()
            .name("bullshark-store".into())
            .spawn(move || {
                let mut next_prune = Instant::now() + Duration::from_secs(1);
                let mut pending_command: Option<StoreCommand> = None;
                loop {
                    let command = match pending_command.take() {
                        Some(cmd) => cmd,
                        None => match rx.blocking_recv() {
                            Some(cmd) => cmd,
                            None => break,
                        },
                    };
                    if !obligations.is_empty() && Instant::now() >= next_prune {
                        obligations.retain(|_, waiters| {
                            waiters.retain(|waiter| !waiter.is_closed());
                            !waiters.is_empty()
                        });
                        next_prune = Instant::now() + Duration::from_secs(1);
                    }
                    match command {
                        StoreCommand::Write(key, value) => {
                            let mut entries = vec![(key, value)];
                            while entries.len() < MAX_COALESCED_WRITES {
                                match rx.try_recv() {
                                    Ok(StoreCommand::Write(k, v)) => entries.push((k, v)),
                                    Ok(other) => {
                                        pending_command = Some(other);
                                        break;
                                    }
                                    Err(_) => break,
                                }
                            }
                            Self::put_batch(&db, &mut obligations, entries, &write_opts);
                        }
                        StoreCommand::Read(key, sender) => {
                            let response = db.get(&key);
                            let _ = sender.send(response);
                        }
                        StoreCommand::NotifyRead(key, sender) => {
                            let response = db.get(&key);
                            match response {
                                Ok(None) => obligations
                                    .entry(key)
                                    .or_insert_with(VecDeque::new)
                                    .push_back(sender),
                                _ => {
                                    let _ = sender.send(response.map(|x| x.unwrap()));
                                }
                            }
                        }
                    }
                }
            })
            .expect("Failed to spawn store thread");
        Ok(Self { channel: tx })
    }

    fn put_batch(
        db: &rocksdb::DB,
        obligations: &mut ReadWaiters,
        entries: Vec<(Key, Value)>,
        write_opts: &rocksdb::WriteOptions,
    ) {
        if entries.is_empty() {
            return;
        }
        let mut batch = rocksdb::WriteBatch::default();
        for (key, value) in &entries {
            batch.put(key, value);
        }
        if let Err(error) = db.write_opt(batch, write_opts) {
            eprintln!(
                "RocksDB batch write failed in {}: {}",
                db.path().display(),
                error
            );
        }
        for (key, value) in entries {
            if let Some(mut senders) = obligations.remove(&key) {
                while let Some(sender) = senders.pop_front() {
                    let _ = sender.send(Ok(value.clone()));
                }
            }
        }
    }

    pub async fn write(&mut self, key: Key, value: Value) {
        if let Err(e) = self.channel.send(StoreCommand::Write(key, value)).await {
            panic!("Failed to send Write command to store: {}", e);
        }
    }

    pub async fn read(&mut self, key: Key) -> StoreResult<Option<Value>> {
        let (sender, receiver) = oneshot::channel();
        if let Err(e) = self.channel.send(StoreCommand::Read(key, sender)).await {
            panic!("Failed to send Read command to store: {}", e);
        }
        receiver
            .await
            .expect("Failed to receive reply to Read command from store")
    }

    pub async fn notify_read(&mut self, key: Key) -> StoreResult<Value> {
        let (sender, receiver) = oneshot::channel();
        if let Err(e) = self
            .channel
            .send(StoreCommand::NotifyRead(key, sender))
            .await
        {
            panic!("Failed to send NotifyRead command to store: {}", e);
        }
        receiver
            .await
            .expect("Failed to receive reply to NotifyRead command from store")
    }
}

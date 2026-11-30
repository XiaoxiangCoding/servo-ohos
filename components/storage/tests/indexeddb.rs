/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::sync::{Mutex, MutexGuard, OnceLock, mpsc};
use std::time::Duration;

use profile::mem as profile_mem;
use profile_traits::generic_callback::GenericCallback as ProfileGenericCallback;
use servo_base::generic_channel::{self, GenericSend};
use servo_base::id::{
    PIPELINE_NAMESPACE, PipelineNamespace, PipelineNamespaceId, TEST_PAINTER_ID, WebViewId,
};
use servo_url::{ImmutableOrigin, ServoUrl};
use storage::ClientStorageThreadFactory;
use storage_traits::StorageThreads;
use storage_traits::client_storage::{StorageIdentifier, StorageProxyMap, StorageType};
use storage_traits::indexeddb::{
    AsyncOperation, AsyncReadOnlyOperation, AsyncReadWriteOperation, AsyncSchemaOperation,
    BackendError, BackendResult, ConnectionMsg, IndexedDBGetAllDirection, IndexedDBGetAllResult,
    IndexedDBGetAllResultKind, IndexedDBIndexBackfillEntry, IndexedDBIndexEntry, IndexedDBKeyRange,
    IndexedDBKeyType, IndexedDBObjectStore, IndexedDBThreadMsg, IndexedDBTxnMode, KeyPath,
    PutItemResult, SyncOperation, TxnCompleteMsg,
};
use tempfile::TempDir;
use uuid::Uuid;

const TIMEOUT: Duration = Duration::from_secs(5);

static INDEXEDDB_TEST_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn indexeddb_test_lock() -> &'static Mutex<()> {
    INDEXEDDB_TEST_LOCK.get_or_init(|| Mutex::new(()))
}

fn install_test_namespace() {
    if PIPELINE_NAMESPACE.get().is_none() {
        PipelineNamespace::install(PipelineNamespaceId(1));
    }
}

fn shutdown_storage_group(threads: &StorageThreads) {
    let (client_sender, client_receiver) = generic_channel::channel().unwrap();
    GenericSend::send(
        threads,
        storage_traits::client_storage::ClientStorageThreadMessage::Exit(client_sender),
    )
    .expect("failed to send client storage exit");
    client_receiver
        .recv()
        .expect("failed to receive client storage exit ack");

    let (idb_sender, idb_receiver) = generic_channel::channel().unwrap();
    GenericSend::send(
        threads,
        IndexedDBThreadMsg::Sync(SyncOperation::Exit(idb_sender)),
    )
    .expect("failed to send indexeddb exit");
    idb_receiver
        .recv()
        .expect("failed to receive indexeddb exit ack");

    let (web_storage_sender, web_storage_receiver) = generic_channel::channel().unwrap();
    GenericSend::send(
        threads,
        storage_traits::webstorage_thread::WebStorageThreadMsg::Exit(web_storage_sender),
    )
    .expect("failed to send web storage exit");
    web_storage_receiver
        .recv()
        .expect("failed to receive web storage exit ack");
}

struct IndexedDbTestContext {
    _client_handle: storage_traits::client_storage::ClientStorageThreadHandle,
    _test_lock: MutexGuard<'static, ()>,
    _temp_dir: TempDir,
    private_threads: StorageThreads,
    public_threads: StorageThreads,
    proxy_map: StorageProxyMap,
    origin: ImmutableOrigin,
    shutdown: Cell<bool>,
}

impl IndexedDbTestContext {
    fn new() -> Self {
        install_test_namespace();
        let test_lock = indexeddb_test_lock()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let temp_dir = tempfile::tempdir().unwrap();
        let config_dir = temp_dir.path().to_path_buf();
        let client_handle: storage_traits::client_storage::ClientStorageThreadHandle =
            ClientStorageThreadFactory::new(Some(config_dir.clone()), false);
        let mem_profiler_chan = profile_mem::Profiler::create();
        let (private_threads, public_threads) =
            storage::new_storage_threads(mem_profiler_chan, Some(config_dir), false);
        let origin = ServoUrl::parse("https://example.com").unwrap().origin();
        let proxy_map = client_handle
            .obtain_a_storage_bottle_map(
                StorageType::Local,
                Some(WebViewId::new(TEST_PAINTER_ID)),
                StorageIdentifier::IndexedDB,
                origin.clone(),
            )
            .recv()
            .unwrap()
            .unwrap();

        Self {
            _client_handle: client_handle,
            _test_lock: test_lock,
            _temp_dir: temp_dir,
            private_threads,
            public_threads,
            proxy_map,
            origin,
            shutdown: Cell::new(false),
        }
    }

    fn shutdown(&self) {
        if self.shutdown.replace(true) {
            return;
        }

        shutdown_storage_group(&self.private_threads);
        shutdown_storage_group(&self.public_threads);
    }
}

impl Drop for IndexedDbTestContext {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn recv_timeout<T>(receiver: &generic_channel::GenericReceiver<T>, what: &str) -> T
where
    T: for<'de> serde::Deserialize<'de> + serde::Serialize,
{
    receiver
        .try_recv_timeout(TIMEOUT)
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

fn make_profile_callback<T>() -> (ProfileGenericCallback<T>, mpsc::Receiver<Option<T>>)
where
    T: for<'de> serde::Deserialize<'de> + serde::Serialize + Send + 'static,
{
    let (sender, receiver) = mpsc::channel();
    let callback = ProfileGenericCallback::new(move |result| {
        let _ = sender.send(result.ok());
    })
    .unwrap();
    (callback, receiver)
}

fn recv_callback_timeout<T>(receiver: &mpsc::Receiver<Option<T>>, what: &str) -> T {
    receiver
        .recv_timeout(TIMEOUT)
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
        .unwrap_or_else(|| panic!("{what} callback failed"))
}

fn open_database(
    ctx: &IndexedDbTestContext,
    db_name: &str,
    version: Option<u64>,
) -> mpsc::Receiver<Option<ConnectionMsg>> {
    open_database_with_id(ctx, db_name, version, Uuid::new_v4()).1
}

fn open_database_with_id(
    ctx: &IndexedDbTestContext,
    db_name: &str,
    version: Option<u64>,
    id: Uuid,
) -> (Uuid, mpsc::Receiver<Option<ConnectionMsg>>) {
    let (sender, receiver) = make_profile_callback();
    GenericSend::send(
        &ctx.private_threads,
        IndexedDBThreadMsg::Sync(SyncOperation::OpenDatabase(
            sender,
            ctx.origin.clone(),
            db_name.to_string(),
            version,
            id,
            ctx.proxy_map.clone(),
        )),
    )
    .unwrap();
    (id, receiver)
}

/// Schema operations run through the versionchange transaction, exactly like
/// script does (`idbdatabase.rs`). Their callback only ever carries an error,
/// so a receiver that stays empty means the operation succeeded.
fn send_schema_operation(
    ctx: &IndexedDbTestContext,
    db_name: &str,
    store_name: &str,
    transaction: u64,
    operation: AsyncSchemaOperation,
) {
    GenericSend::send(
        &ctx.private_threads,
        IndexedDBThreadMsg::AsyncSchemaOperation {
            origin: ctx.origin.clone(),
            database_name: db_name.to_string(),
            store_name: store_name.to_string(),
            operation,
            transaction_serial_number: transaction,
        },
    )
    .unwrap();
}

fn create_object_store(
    ctx: &IndexedDbTestContext,
    db_name: &str,
    store_name: &str,
    transaction: u64,
    key_path: Option<KeyPath>,
    auto_increment: bool,
) -> mpsc::Receiver<Option<BackendError>> {
    let (callback, receiver) = make_profile_callback();
    send_schema_operation(
        ctx,
        db_name,
        store_name,
        transaction,
        AsyncSchemaOperation::CreateObjectStore {
            callback,
            key_path,
            auto_increment,
        },
    );
    receiver
}

fn create_index(
    ctx: &IndexedDbTestContext,
    db_name: &str,
    store_name: &str,
    transaction: u64,
    index_name: &str,
    key_path: KeyPath,
    unique: bool,
    multi_entry: bool,
) -> mpsc::Receiver<Option<BackendError>> {
    let (callback, receiver) = make_profile_callback();
    send_schema_operation(
        ctx,
        db_name,
        store_name,
        transaction,
        AsyncSchemaOperation::CreateIndex {
            callback,
            index_name: index_name.to_string(),
            key_path,
            unique,
            multi_entry,
            entries: Vec::new(),
        },
    );
    receiver
}

fn create_index_with_entries(
    ctx: &IndexedDbTestContext,
    db_name: &str,
    store_name: &str,
    transaction: u64,
    index_name: &str,
    key_path: KeyPath,
    unique: bool,
    multi_entry: bool,
    entries: Vec<IndexedDBIndexBackfillEntry>,
) -> mpsc::Receiver<Option<BackendError>> {
    let (callback, receiver) = make_profile_callback();
    send_schema_operation(
        ctx,
        db_name,
        store_name,
        transaction,
        AsyncSchemaOperation::CreateIndex {
            callback,
            index_name: index_name.to_string(),
            key_path,
            unique,
            multi_entry,
            entries,
        },
    );
    receiver
}

/// A schema operation that ran without error leaves its callback channel
/// empty. Only call this once the connection message proves the batch ran.
fn expect_no_schema_error(receiver: &mpsc::Receiver<Option<BackendError>>, what: &str) {
    if let Ok(reported) = receiver.try_recv() {
        panic!("{what} was expected to succeed, got {reported:?}");
    }
}

fn get_object_store(
    ctx: &IndexedDbTestContext,
    db_name: &str,
    store_name: &str,
) -> IndexedDBObjectStore {
    let (sender, receiver) = generic_channel::channel().unwrap();
    GenericSend::send(
        &ctx.private_threads,
        IndexedDBThreadMsg::Sync(SyncOperation::GetObjectStore(
            sender,
            ctx.origin.clone(),
            db_name.to_string(),
            store_name.to_string(),
        )),
    )
    .unwrap();
    recv_timeout(&receiver, "get object store reply").unwrap()
}

fn get_version(ctx: &IndexedDbTestContext, db_name: &str) -> u64 {
    let (sender, receiver) = generic_channel::channel().unwrap();
    GenericSend::send(
        &ctx.private_threads,
        IndexedDBThreadMsg::Sync(SyncOperation::Version(
            sender,
            ctx.origin.clone(),
            db_name.to_string(),
        )),
    )
    .unwrap();
    recv_timeout(&receiver, "version reply").unwrap()
}

fn create_transaction(
    ctx: &IndexedDbTestContext,
    db_name: &str,
    mode: IndexedDBTxnMode,
    scope: Vec<String>,
) -> u64 {
    create_transaction_for_connection(ctx, db_name, None, mode, scope)
}

fn create_transaction_for_connection(
    ctx: &IndexedDbTestContext,
    db_name: &str,
    connection_id: Option<Uuid>,
    mode: IndexedDBTxnMode,
    scope: Vec<String>,
) -> u64 {
    let (sender, receiver) = generic_channel::channel().unwrap();
    GenericSend::send(
        &ctx.private_threads,
        IndexedDBThreadMsg::Sync(SyncOperation::CreateTransaction {
            sender,
            origin: ctx.origin.clone(),
            db_name: db_name.to_string(),
            connection_id,
            mode,
            scope,
        }),
    )
    .unwrap();
    recv_timeout(&receiver, "create transaction reply").unwrap()
}

fn commit_transaction(
    ctx: &IndexedDbTestContext,
    db_name: &str,
    txn: u64,
) -> mpsc::Receiver<Option<TxnCompleteMsg>> {
    let (sender, receiver) = make_profile_callback();
    GenericSend::send(
        &ctx.private_threads,
        IndexedDBThreadMsg::Sync(SyncOperation::Commit(
            sender,
            ctx.origin.clone(),
            db_name.to_string(),
            txn,
        )),
    )
    .unwrap();
    receiver
}

/// Mirror script's commit choreography for a versionchange transaction
/// (`idbtransaction.rs`): the upgrade is only reported finished once the
/// backend has confirmed the queued schema batch is durable.
fn commit_upgrade_transaction(ctx: &IndexedDbTestContext, db_name: &str, transaction: u64) {
    let receiver = commit_transaction(ctx, db_name, transaction);
    recv_callback_timeout(&receiver, "upgrade commit reply")
        .result
        .expect("the upgrade transaction failed to commit");
    finish_upgrade_transaction(ctx, transaction, db_name, true);
    finish_transaction(ctx, db_name, transaction);
}

/// Mirror script's abort choreography for a versionchange transaction
/// (`idbtransaction.rs`): the backend abort is requested first and only its
/// reply — which waits out a running batch — releases the upgrade. Reporting
/// the upgrade finished without it would race the queued schema batch.
fn abort_upgrade_transaction(ctx: &IndexedDbTestContext, db_name: &str, transaction: u64) {
    let receiver = abort_transaction(ctx, db_name, transaction);
    recv_callback_timeout(&receiver, "upgrade abort reply");
    finish_upgrade_transaction(ctx, transaction, db_name, false);
    finish_transaction(ctx, db_name, transaction);
}

fn close_database(ctx: &IndexedDbTestContext, id: Uuid, db_name: &str) {
    GenericSend::send(
        &ctx.private_threads,
        IndexedDBThreadMsg::Sync(SyncOperation::CloseDatabase(
            ctx.origin.clone(),
            id,
            db_name.to_string(),
        )),
    )
    .unwrap();
}

fn delete_database(
    ctx: &IndexedDbTestContext,
    id: Uuid,
    db_name: &str,
) -> (
    mpsc::Receiver<Option<BackendResult<u64>>>,
    mpsc::Receiver<Option<ConnectionMsg>>,
) {
    let (sender, receiver) = make_profile_callback();
    let (event_sender, event_receiver) = make_profile_callback();
    GenericSend::send(
        &ctx.private_threads,
        IndexedDBThreadMsg::Sync(SyncOperation::DeleteDatabase(
            sender,
            event_sender,
            ctx.origin.clone(),
            db_name.to_string(),
            ctx.proxy_map.clone(),
            id,
        )),
    )
    .unwrap();
    (receiver, event_receiver)
}

fn notify_end_of_version_change(
    ctx: &IndexedDbTestContext,
    id: Uuid,
    db_name: &str,
    old_version: u64,
    from_connection: Uuid,
) {
    GenericSend::send(
        &ctx.private_threads,
        IndexedDBThreadMsg::Sync(SyncOperation::NotifyEndOfVersionChange {
            id,
            name: db_name.to_string(),
            old_version,
            origin: ctx.origin.clone(),
            from_connection: Some(from_connection),
        }),
    )
    .unwrap();
}

fn recv_event_timeout(
    receiver: &mpsc::Receiver<Option<ConnectionMsg>>,
    what: &str,
) -> ConnectionMsg {
    recv_callback_timeout(receiver, what)
}

fn recv_lifecycle_event(
    receiver: &mpsc::Receiver<Option<ConnectionMsg>>,
    what: &str,
) -> ConnectionMsg {
    loop {
        match recv_event_timeout(receiver, what) {
            ConnectionMsg::TxnMaybeCommit { .. } => continue,
            event => return event,
        }
    }
}

fn expect_no_event(receiver: &mpsc::Receiver<Option<ConnectionMsg>>, what: &str) {
    assert!(
        receiver.recv_timeout(Duration::from_millis(150)).is_err(),
        "unexpected event while {what}"
    );
}

fn expect_no_delete_result(receiver: &mpsc::Receiver<Option<BackendResult<u64>>>, what: &str) {
    assert!(
        receiver.recv_timeout(Duration::from_millis(150)).is_err(),
        "unexpected delete result while {what}"
    );
}

fn open_database_with_initial_store(
    ctx: &IndexedDbTestContext,
    db_name: &str,
    store_name: &str,
) -> (Uuid, mpsc::Receiver<Option<ConnectionMsg>>) {
    let receiver = open_database(ctx, db_name, Some(1));
    loop {
        match recv_callback_timeout(&receiver, "initial database open reply") {
            ConnectionMsg::Upgrade { transaction, .. } => {
                create_object_store(ctx, db_name, store_name, transaction, None, false);
                commit_upgrade_transaction(ctx, db_name, transaction);
            },
            ConnectionMsg::Connection { id, upgraded, .. } => {
                assert!(upgraded);
                return (id, receiver);
            },
            other => panic!("unexpected initial database open message: {other:?}"),
        }
    }
}

fn finish_upgrade_transaction(
    ctx: &IndexedDbTestContext,
    txn: u64,
    db_name: &str,
    committed: bool,
) {
    GenericSend::send(
        &ctx.private_threads,
        IndexedDBThreadMsg::Sync(SyncOperation::UpgradeTransactionFinished {
            txn,
            db_name: db_name.to_string(),
            origin: ctx.origin.clone(),
            committed,
        }),
    )
    .unwrap();
}

fn mark_request_handled(ctx: &IndexedDbTestContext, db_name: &str, txn: u64, request_id: u64) {
    GenericSend::send(
        &ctx.private_threads,
        IndexedDBThreadMsg::Sync(SyncOperation::RequestHandled {
            origin: ctx.origin.clone(),
            db_name: db_name.to_string(),
            txn,
            request_id,
        }),
    )
    .unwrap();
}

fn finish_transaction(ctx: &IndexedDbTestContext, db_name: &str, txn: u64) {
    GenericSend::send(
        &ctx.private_threads,
        IndexedDBThreadMsg::Sync(SyncOperation::TransactionFinished {
            origin: ctx.origin.clone(),
            db_name: db_name.to_string(),
            txn,
        }),
    )
    .unwrap();
}

fn put_item(
    ctx: &IndexedDbTestContext,
    db_name: &str,
    store_name: &str,
    txn: u64,
    key: IndexedDBKeyType,
    value: Vec<u8>,
) -> mpsc::Receiver<Option<BackendResult<PutItemResult>>> {
    put_item_request(ctx, db_name, store_name, txn, 1, Some(key), value, true)
}

fn put_item_request(
    ctx: &IndexedDbTestContext,
    db_name: &str,
    store_name: &str,
    txn: u64,
    request_id: u64,
    key: Option<IndexedDBKeyType>,
    value: Vec<u8>,
    should_overwrite: bool,
) -> mpsc::Receiver<Option<BackendResult<PutItemResult>>> {
    let (sender, receiver) = make_profile_callback();
    GenericSend::send(
        &ctx.private_threads,
        IndexedDBThreadMsg::Async(
            ctx.origin.clone(),
            db_name.to_string(),
            store_name.to_string(),
            txn,
            request_id,
            IndexedDBTxnMode::Readwrite,
            AsyncOperation::ReadWrite(AsyncReadWriteOperation::PutItem {
                callback: sender,
                key,
                value,
                should_overwrite,
                index_entries: Vec::new(),
                key_generator_current_number: None,
            }),
        ),
    )
    .unwrap();
    receiver
}

fn put_item_with_indexes_request(
    ctx: &IndexedDbTestContext,
    db_name: &str,
    store_name: &str,
    txn: u64,
    request_id: u64,
    key: IndexedDBKeyType,
    value: Vec<u8>,
    index_entries: Vec<IndexedDBIndexEntry>,
) -> mpsc::Receiver<Option<BackendResult<PutItemResult>>> {
    let (sender, receiver) = make_profile_callback();
    GenericSend::send(
        &ctx.private_threads,
        IndexedDBThreadMsg::Async(
            ctx.origin.clone(),
            db_name.to_string(),
            store_name.to_string(),
            txn,
            request_id,
            IndexedDBTxnMode::Readwrite,
            AsyncOperation::ReadWrite(AsyncReadWriteOperation::PutItem {
                callback: sender,
                key: Some(key),
                value,
                should_overwrite: true,
                index_entries,
                key_generator_current_number: None,
            }),
        ),
    )
    .unwrap();
    receiver
}

fn get_all_keys_request(
    ctx: &IndexedDbTestContext,
    db_name: &str,
    store_name: &str,
    txn: u64,
    key_range: IndexedDBKeyRange,
    request_id: u64,
) -> mpsc::Receiver<Option<BackendResult<Vec<IndexedDBKeyType>>>> {
    let (sender, receiver) = make_profile_callback();
    GenericSend::send(
        &ctx.private_threads,
        IndexedDBThreadMsg::Async(
            ctx.origin.clone(),
            db_name.to_string(),
            store_name.to_string(),
            txn,
            request_id,
            IndexedDBTxnMode::Readonly,
            AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetAllKeys {
                callback: sender,
                key_range,
                count: None,
                index_name: None,
            }),
        ),
    )
    .unwrap();
    receiver
}

fn get_all_keys_for_index_request(
    ctx: &IndexedDbTestContext,
    db_name: &str,
    store_name: &str,
    index_name: &str,
    txn: u64,
    key_range: IndexedDBKeyRange,
    request_id: u64,
) -> mpsc::Receiver<Option<BackendResult<Vec<IndexedDBKeyType>>>> {
    let (sender, receiver) = make_profile_callback();
    GenericSend::send(
        &ctx.private_threads,
        IndexedDBThreadMsg::Async(
            ctx.origin.clone(),
            db_name.to_string(),
            store_name.to_string(),
            txn,
            request_id,
            IndexedDBTxnMode::Readonly,
            AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetAllKeys {
                callback: sender,
                key_range,
                count: None,
                index_name: Some(index_name.to_string()),
            }),
        ),
    )
    .unwrap();
    receiver
}

fn get_all_items_for_index_request(
    ctx: &IndexedDbTestContext,
    db_name: &str,
    store_name: &str,
    index_name: &str,
    txn: u64,
    key_range: IndexedDBKeyRange,
    request_id: u64,
) -> mpsc::Receiver<Option<BackendResult<Vec<Vec<u8>>>>> {
    let (sender, receiver) = make_profile_callback();
    GenericSend::send(
        &ctx.private_threads,
        IndexedDBThreadMsg::Async(
            ctx.origin.clone(),
            db_name.to_string(),
            store_name.to_string(),
            txn,
            request_id,
            IndexedDBTxnMode::Readonly,
            AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetAllItems {
                callback: sender,
                key_range,
                count: None,
                index_name: Some(index_name.to_string()),
            }),
        ),
    )
    .unwrap();
    receiver
}

fn get_all_records_for_index_request(
    ctx: &IndexedDbTestContext,
    db_name: &str,
    store_name: &str,
    index_name: &str,
    txn: u64,
    key_range: IndexedDBKeyRange,
    direction: IndexedDBGetAllDirection,
    count: Option<u32>,
    request_id: u64,
) -> mpsc::Receiver<Option<BackendResult<IndexedDBGetAllResult>>> {
    let (sender, receiver) = make_profile_callback();
    GenericSend::send(
        &ctx.private_threads,
        IndexedDBThreadMsg::Async(
            ctx.origin.clone(),
            db_name.to_string(),
            store_name.to_string(),
            txn,
            request_id,
            IndexedDBTxnMode::Readonly,
            AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetAllRecords {
                callback: sender,
                key_range,
                count,
                index_name: Some(index_name.to_string()),
                direction,
                primary_key_is_key: false,
                result_kind: IndexedDBGetAllResultKind::Records,
            }),
        ),
    )
    .unwrap();
    receiver
}

fn get_all_keys_records_request(
    ctx: &IndexedDbTestContext,
    db_name: &str,
    store_name: &str,
    index_name: &str,
    txn: u64,
    request_id: u64,
) -> mpsc::Receiver<Option<BackendResult<IndexedDBGetAllResult>>> {
    let (sender, receiver) = make_profile_callback();
    GenericSend::send(
        &ctx.private_threads,
        IndexedDBThreadMsg::Async(
            ctx.origin.clone(),
            db_name.to_string(),
            store_name.to_string(),
            txn,
            request_id,
            IndexedDBTxnMode::Readonly,
            AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetAllRecords {
                callback: sender,
                key_range: IndexedDBKeyRange::default(),
                count: None,
                index_name: Some(index_name.to_string()),
                direction: IndexedDBGetAllDirection::Next,
                primary_key_is_key: false,
                result_kind: IndexedDBGetAllResultKind::Keys,
            }),
        ),
    )
    .unwrap();
    receiver
}

fn count_index_request(
    ctx: &IndexedDbTestContext,
    db_name: &str,
    store_name: &str,
    index_name: &str,
    txn: u64,
    key_range: IndexedDBKeyRange,
    request_id: u64,
) -> mpsc::Receiver<Option<BackendResult<u64>>> {
    let (sender, receiver) = make_profile_callback();
    GenericSend::send(
        &ctx.private_threads,
        IndexedDBThreadMsg::Async(
            ctx.origin.clone(),
            db_name.to_string(),
            store_name.to_string(),
            txn,
            request_id,
            IndexedDBTxnMode::Readonly,
            AsyncOperation::ReadOnly(AsyncReadOnlyOperation::Count {
                callback: sender,
                key_range,
                index_name: Some(index_name.to_string()),
            }),
        ),
    )
    .unwrap();
    receiver
}

fn get_item(
    ctx: &IndexedDbTestContext,
    db_name: &str,
    store_name: &str,
    txn: u64,
    key: IndexedDBKeyType,
) -> mpsc::Receiver<Option<BackendResult<Option<Vec<u8>>>>> {
    let request_id = 1;
    let (sender, receiver) = make_profile_callback();
    GenericSend::send(
        &ctx.private_threads,
        IndexedDBThreadMsg::Async(
            ctx.origin.clone(),
            db_name.to_string(),
            store_name.to_string(),
            txn,
            request_id,
            IndexedDBTxnMode::Readonly,
            AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetItem {
                callback: sender,
                key_range: IndexedDBKeyRange::only(key),
                index_name: None,
            }),
        ),
    )
    .unwrap();
    receiver
}

fn remove_item(
    ctx: &IndexedDbTestContext,
    db_name: &str,
    store_name: &str,
    txn: u64,
    key: IndexedDBKeyType,
) -> mpsc::Receiver<Option<BackendResult<()>>> {
    let request_id = 1;
    let (sender, receiver) = make_profile_callback();
    GenericSend::send(
        &ctx.private_threads,
        IndexedDBThreadMsg::Async(
            ctx.origin.clone(),
            db_name.to_string(),
            store_name.to_string(),
            txn,
            request_id,
            IndexedDBTxnMode::Readwrite,
            AsyncOperation::ReadWrite(AsyncReadWriteOperation::RemoveItem {
                callback: sender,
                key_range: IndexedDBKeyRange::only(key),
            }),
        ),
    )
    .unwrap();
    receiver
}

fn remove_item_request(
    ctx: &IndexedDbTestContext,
    db_name: &str,
    store_name: &str,
    txn: u64,
    key_range: IndexedDBKeyRange,
) -> mpsc::Receiver<Option<BackendResult<()>>> {
    let request_id = 1;
    let (sender, receiver) = make_profile_callback();
    GenericSend::send(
        &ctx.private_threads,
        IndexedDBThreadMsg::Async(
            ctx.origin.clone(),
            db_name.to_string(),
            store_name.to_string(),
            txn,
            request_id,
            IndexedDBTxnMode::Readwrite,
            AsyncOperation::ReadWrite(AsyncReadWriteOperation::RemoveItem {
                callback: sender,
                key_range,
            }),
        ),
    )
    .unwrap();
    receiver
}

fn clear_items(
    ctx: &IndexedDbTestContext,
    db_name: &str,
    store_name: &str,
    txn: u64,
) -> mpsc::Receiver<Option<BackendResult<()>>> {
    let request_id = 1;
    let (sender, receiver) = make_profile_callback();
    GenericSend::send(
        &ctx.private_threads,
        IndexedDBThreadMsg::Async(
            ctx.origin.clone(),
            db_name.to_string(),
            store_name.to_string(),
            txn,
            request_id,
            IndexedDBTxnMode::Readwrite,
            AsyncOperation::ReadWrite(AsyncReadWriteOperation::Clear(sender)),
        ),
    )
    .unwrap();
    receiver
}

fn expect_upgrade_and_initialize_database(
    ctx: &IndexedDbTestContext,
    db_name: &str,
    store_name: &str,
    index_name: &str,
    store_key_path: Option<KeyPath>,
) -> Uuid {
    expect_upgrade_and_initialize_database_with_index(
        ctx,
        db_name,
        store_name,
        index_name,
        KeyPath::String("author".to_string()),
        false,
        false,
        store_key_path,
    )
}

#[expect(clippy::too_many_arguments)]
fn expect_upgrade_and_initialize_database_with_index(
    ctx: &IndexedDbTestContext,
    db_name: &str,
    store_name: &str,
    index_name: &str,
    index_key_path: KeyPath,
    unique: bool,
    multi_entry: bool,
    store_key_path: Option<KeyPath>,
) -> Uuid {
    let receiver = open_database(ctx, db_name, Some(1));

    loop {
        match recv_callback_timeout(&receiver, "open database reply") {
            ConnectionMsg::Upgrade {
                id: _,
                name,
                version,
                old_version,
                transaction,
                object_store_names,
            } => {
                assert_eq!(name, db_name);
                assert_eq!(version, 1);
                assert_eq!(old_version, 0);
                assert!(object_store_names.is_empty());

                create_object_store(
                    ctx,
                    db_name,
                    store_name,
                    transaction,
                    store_key_path.clone(),
                    false,
                );
                create_index(
                    ctx,
                    db_name,
                    store_name,
                    transaction,
                    index_name,
                    index_key_path.clone(),
                    unique,
                    multi_entry,
                );
                commit_upgrade_transaction(ctx, db_name, transaction);
            },
            ConnectionMsg::Connection {
                id,
                name,
                version,
                upgraded,
                object_store_names,
            } => {
                assert_eq!(name, db_name);
                assert_eq!(version, 1);
                assert!(upgraded);
                assert_eq!(object_store_names, vec![store_name.to_string()]);
                return id;
            },
            other => panic!("unexpected connection message: {other:?}"),
        }
    }
}

fn reopen_database(ctx: &IndexedDbTestContext, db_name: &str, store_name: &str) -> Uuid {
    let receiver = open_database(ctx, db_name, None);
    loop {
        match recv_callback_timeout(&receiver, "reopen database reply") {
            ConnectionMsg::Connection {
                id,
                name,
                version,
                upgraded,
                object_store_names,
            } => {
                assert_eq!(name, db_name);
                assert_eq!(version, 1);
                assert!(!upgraded);
                assert_eq!(object_store_names, vec![store_name.to_string()]);
                return id;
            },
            other => panic!("unexpected reopen message: {other:?}"),
        }
    }
}

#[test]
fn test_indexeddb_roundtrip_and_metadata_persist() {
    let ctx = IndexedDbTestContext::new();
    let db_name = "indexeddb-roundtrip";
    let store_name = "books";
    let index_name = "by_author";
    let connection_id = expect_upgrade_and_initialize_database(
        &ctx,
        db_name,
        store_name,
        index_name,
        Some(KeyPath::String("id".to_string())),
    );

    assert_eq!(get_version(&ctx, db_name), 1);
    let store = get_object_store(&ctx, db_name, store_name);
    assert_eq!(store.name, store_name);
    assert_eq!(store.key_path, Some(KeyPath::String("id".to_string())));
    assert_eq!(store.has_key_generator, false);
    assert_eq!(store.key_generator_current_number, None);
    assert_eq!(store.indexes.len(), 1);
    assert_eq!(store.indexes[0].name, index_name);
    assert_eq!(
        store.indexes[0].key_path,
        KeyPath::String("author".to_string())
    );
    assert!(!store.indexes[0].multi_entry);
    assert!(!store.indexes[0].unique);
    let txn = create_transaction(
        &ctx,
        db_name,
        IndexedDBTxnMode::Readwrite,
        vec![store_name.to_string()],
    );
    let put_result = put_item(
        &ctx,
        db_name,
        store_name,
        txn,
        IndexedDBKeyType::String("book-1".to_string()),
        b"Moby Dick".to_vec(),
    );
    let commit_result = commit_transaction(&ctx, db_name, txn);
    let put_msg = recv_callback_timeout(&put_result, "put item reply").unwrap();
    mark_request_handled(&ctx, db_name, txn, 1);
    let commit_msg = recv_callback_timeout(&commit_result, "commit reply");
    assert_eq!(
        put_msg,
        PutItemResult::Key(IndexedDBKeyType::String("book-1".to_string()))
    );
    assert_eq!(commit_msg.txn, txn);
    assert!(commit_msg.result.is_ok());
    finish_transaction(&ctx, db_name, txn);

    let txn = create_transaction(
        &ctx,
        db_name,
        IndexedDBTxnMode::Readonly,
        vec![store_name.to_string()],
    );
    let roundtrip = get_item(
        &ctx,
        db_name,
        store_name,
        txn,
        IndexedDBKeyType::String("book-1".to_string()),
    );
    let commit_result = commit_transaction(&ctx, db_name, txn);
    let roundtrip_msg = recv_callback_timeout(&roundtrip, "get item reply").unwrap();
    mark_request_handled(&ctx, db_name, txn, 1);
    let commit_msg = recv_callback_timeout(&commit_result, "commit reply");
    assert_eq!(roundtrip_msg, Some(b"Moby Dick".to_vec()));
    assert!(commit_msg.result.is_ok());
    finish_transaction(&ctx, db_name, txn);

    let txn = create_transaction(
        &ctx,
        db_name,
        IndexedDBTxnMode::Readwrite,
        vec![store_name.to_string()],
    );
    let remove_result = remove_item(
        &ctx,
        db_name,
        store_name,
        txn,
        IndexedDBKeyType::String("book-1".to_string()),
    );
    let commit_result = commit_transaction(&ctx, db_name, txn);
    let remove_msg = recv_callback_timeout(&remove_result, "remove item reply");
    mark_request_handled(&ctx, db_name, txn, 1);
    let commit_msg = recv_callback_timeout(&commit_result, "commit reply");
    assert!(remove_msg.is_ok());
    assert!(commit_msg.result.is_ok());
    finish_transaction(&ctx, db_name, txn);

    let txn = create_transaction(
        &ctx,
        db_name,
        IndexedDBTxnMode::Readonly,
        vec![store_name.to_string()],
    );
    let deleted = get_item(
        &ctx,
        db_name,
        store_name,
        txn,
        IndexedDBKeyType::String("book-1".to_string()),
    );
    let commit_result = commit_transaction(&ctx, db_name, txn);
    let deleted_msg = recv_callback_timeout(&deleted, "get deleted item reply").unwrap();
    mark_request_handled(&ctx, db_name, txn, 1);
    let commit_msg = recv_callback_timeout(&commit_result, "commit reply");
    assert_eq!(deleted_msg, None);
    assert!(commit_msg.result.is_ok());
    finish_transaction(&ctx, db_name, txn);

    close_database(&ctx, connection_id, db_name);
    let reopened_id = reopen_database(&ctx, db_name, store_name);
    assert_ne!(reopened_id, Uuid::nil());
    assert_eq!(get_version(&ctx, db_name), 1);
    let reopened_store = get_object_store(&ctx, db_name, store_name);
    assert_eq!(reopened_store.indexes.len(), 1);

    ctx.shutdown();
}

#[test]
fn test_indexeddb_store_names_support_nul_bytes() {
    let ctx = IndexedDbTestContext::new();
    let db_name = "indexeddb-nul";
    let store_name = "books\0archive";

    let connection_id = expect_upgrade_and_initialize_database(
        &ctx,
        db_name,
        store_name,
        "by_author",
        Some(KeyPath::String("id".to_string())),
    );

    let store = get_object_store(&ctx, db_name, store_name);
    assert_eq!(store.name, store_name);

    close_database(&ctx, connection_id, db_name);
    let reopened_id = reopen_database(&ctx, db_name, store_name);
    assert_ne!(reopened_id, Uuid::nil());
    let reopened_store = get_object_store(&ctx, db_name, store_name);
    assert_eq!(reopened_store.name, store_name);

    ctx.shutdown();
}

#[test]
fn test_indexeddb_version_upgrade_persists_metadata() {
    let ctx = IndexedDbTestContext::new();
    let db_name = "indexeddb-upgrade";
    let store_name = "books";

    let connection_id = expect_upgrade_and_initialize_database(
        &ctx,
        db_name,
        store_name,
        "by_author",
        Some(KeyPath::String("id".to_string())),
    );
    close_database(&ctx, connection_id, db_name);

    let receiver = open_database(&ctx, db_name, Some(2));
    let _upgraded_id = loop {
        match recv_callback_timeout(&receiver, "upgrade database reply") {
            ConnectionMsg::Upgrade {
                id: _,
                name,
                version,
                old_version,
                transaction,
                object_store_names,
            } => {
                assert_eq!(name, db_name);
                assert_eq!(old_version, 1);
                assert_eq!(version, 2);
                assert_eq!(object_store_names, vec![store_name.to_string()]);
                finish_upgrade_transaction(&ctx, transaction, db_name, true);
            },
            ConnectionMsg::Connection {
                id,
                name,
                version,
                upgraded,
                object_store_names,
            } => {
                assert_eq!(name, db_name);
                assert_eq!(version, 2);
                assert!(upgraded);
                assert_eq!(object_store_names, vec![store_name.to_string()]);
                break id;
            },
            other => panic!("unexpected upgrade message: {other:?}"),
        }
    };

    assert_eq!(get_version(&ctx, db_name), 2);
    ctx.shutdown();
}

/// Recreating an existing store is not a backend error: the engine reports
/// `AlreadyExists` and leaves the schema alone. Script rejects the duplicate
/// before it gets here, so this pins the engine's own behaviour.
#[test]
fn test_indexeddb_duplicate_store_is_not_an_error() {
    let ctx = IndexedDbTestContext::new();
    let db_name = "indexeddb-duplicate-store";
    let store_name = "books";
    let key_path = Some(KeyPath::String("id".to_string()));
    let connection_id = expect_upgrade_and_initialize_database(
        &ctx,
        db_name,
        store_name,
        "by_author",
        key_path.clone(),
    );
    close_database(&ctx, connection_id, db_name);

    let receiver = open_database(&ctx, db_name, Some(2));
    let mut duplicate = None;
    let connection_id = loop {
        match recv_callback_timeout(&receiver, "duplicate-store upgrade reply") {
            ConnectionMsg::Upgrade { transaction, .. } => {
                duplicate = Some(create_object_store(
                    &ctx,
                    db_name,
                    store_name,
                    transaction,
                    key_path.clone(),
                    false,
                ));
                commit_upgrade_transaction(&ctx, db_name, transaction);
            },
            ConnectionMsg::Connection {
                id,
                object_store_names,
                ..
            } => {
                assert_eq!(object_store_names, vec![store_name.to_string()]);
                break id;
            },
            other => panic!("unexpected duplicate-store message: {other:?}"),
        }
    };

    expect_no_schema_error(
        &duplicate.expect("the upgrade transaction never started"),
        "recreating an existing object store",
    );

    close_database(&ctx, connection_id, db_name);
    ctx.shutdown();
}

fn abort_transaction(
    ctx: &IndexedDbTestContext,
    db_name: &str,
    txn: u64,
) -> mpsc::Receiver<Option<TxnCompleteMsg>> {
    let (sender, receiver) = make_profile_callback();
    GenericSend::send(
        &ctx.private_threads,
        IndexedDBThreadMsg::Sync(SyncOperation::Abort(
            sender,
            ctx.origin.clone(),
            db_name.to_string(),
            txn,
        )),
    )
    .unwrap();
    receiver
}

#[test]
fn test_indexeddb_aborted_transaction_restores_pre_transaction_state() {
    let ctx = IndexedDbTestContext::new();
    let db_name = "indexeddb-abort-txn";
    let store_name = "books";
    let connection_id = expect_upgrade_and_initialize_database(
        &ctx,
        db_name,
        store_name,
        "by_author",
        Some(KeyPath::String("id".to_string())),
    );

    // Write inside a transaction, then abort instead of committing. The queued
    // request must never reach the backing store, so no reply is awaited on the
    // put callback. An earlier live transaction over the same store keeps the
    // aborted one from starting: the backend drops queued requests on abort but
    // has no rollback for a batch it already ran
    // (<https://w3c.github.io/IndexedDB/#abort-a-transaction> step 2 is a TODO).
    let blocking_txn = create_transaction(
        &ctx,
        db_name,
        IndexedDBTxnMode::Readwrite,
        vec![store_name.to_string()],
    );
    let txn = create_transaction(
        &ctx,
        db_name,
        IndexedDBTxnMode::Readwrite,
        vec![store_name.to_string()],
    );
    let _put_result = put_item(
        &ctx,
        db_name,
        store_name,
        txn,
        IndexedDBKeyType::String("book-aborted".to_string()),
        b"Never Committed".to_vec(),
    );
    let abort_result = abort_transaction(&ctx, db_name, txn);
    let abort_msg = recv_callback_timeout(&abort_result, "abort reply");
    assert_eq!(abort_msg.txn, txn);
    // An aborted transaction completes with Err(Abort); that error IS the
    // abort signal script uses to fire the abort event, not a failure.
    assert!(matches!(
        abort_msg.result,
        Err(storage_traits::indexeddb::BackendError::Abort)
    ));
    finish_transaction(&ctx, db_name, txn);
    finish_transaction(&ctx, db_name, blocking_txn);

    // <https://w3c.github.io/IndexedDB/#abort-a-transaction>
    // "... the implementation must undo (roll back) any changes that were
    // made to the database during that transaction."
    // The pre-transaction state is restored: the key is absent.
    let txn = create_transaction(
        &ctx,
        db_name,
        IndexedDBTxnMode::Readonly,
        vec![store_name.to_string()],
    );
    let lookup = get_item(
        &ctx,
        db_name,
        store_name,
        txn,
        IndexedDBKeyType::String("book-aborted".to_string()),
    );
    let commit_result = commit_transaction(&ctx, db_name, txn);
    let lookup_msg = recv_callback_timeout(&lookup, "get aborted item reply").unwrap();
    mark_request_handled(&ctx, db_name, txn, 1);
    let commit_msg = recv_callback_timeout(&commit_result, "commit reply");
    assert_eq!(lookup_msg, None);
    assert!(commit_msg.result.is_ok());
    finish_transaction(&ctx, db_name, txn);

    close_database(&ctx, connection_id, db_name);
    ctx.shutdown();
}

#[test]
fn test_indexeddb_aborted_upgrade_reverts_version_and_stores() {
    let ctx = IndexedDbTestContext::new();
    let db_name = "indexeddb-abort-upgrade";
    let store_name = "books";
    let connection_id = expect_upgrade_and_initialize_database(
        &ctx,
        db_name,
        store_name,
        "by_author",
        Some(KeyPath::String("id".to_string())),
    );

    // Commit one row so the aborted upgrade can be shown to leave data intact.
    let txn = create_transaction(
        &ctx,
        db_name,
        IndexedDBTxnMode::Readwrite,
        vec![store_name.to_string()],
    );
    let put_result = put_item(
        &ctx,
        db_name,
        store_name,
        txn,
        IndexedDBKeyType::String("book-1".to_string()),
        b"Moby Dick".to_vec(),
    );
    let commit_result = commit_transaction(&ctx, db_name, txn);
    recv_callback_timeout(&put_result, "put item reply").unwrap();
    mark_request_handled(&ctx, db_name, txn, 1);
    let commit_msg = recv_callback_timeout(&commit_result, "commit reply");
    assert!(commit_msg.result.is_ok());
    finish_transaction(&ctx, db_name, txn);
    close_database(&ctx, connection_id, db_name);

    // Request an upgrade to version 2, create a store inside the upgrade
    // transaction, then finish it WITHOUT committing. Per
    // https://w3c.github.io/IndexedDB/#abort-an-upgrade-transaction the open
    // request is aborted and the database reverts to its pre-upgrade state.
    let receiver = open_database(&ctx, db_name, Some(2));
    let aborted;
    loop {
        match recv_callback_timeout(&receiver, "upgrade-to-v2 reply") {
            ConnectionMsg::Upgrade {
                id: _,
                name,
                version,
                old_version,
                transaction,
                object_store_names,
            } => {
                assert_eq!(name, db_name);
                assert_eq!(version, 2);
                assert_eq!(old_version, 1);
                assert_eq!(object_store_names, vec![store_name.to_string()]);
                create_object_store(&ctx, db_name, "phantom", transaction, None, false);
                abort_upgrade_transaction(&ctx, db_name, transaction);
            },
            ConnectionMsg::AbortError { name, id: _ } => {
                assert_eq!(name, db_name);
                aborted = true;
                break;
            },
            other => panic!("unexpected upgrade-abort message: {other:?}"),
        }
    }
    assert!(aborted, "aborted upgrade must abort the open request");

    // Version reverted, the phantom store is gone, and only the original
    // store (with its data) remains.
    assert_eq!(get_version(&ctx, db_name), 1);
    let connection_id = reopen_database(&ctx, db_name, store_name);

    let txn = create_transaction(
        &ctx,
        db_name,
        IndexedDBTxnMode::Readonly,
        vec![store_name.to_string()],
    );
    let lookup = get_item(
        &ctx,
        db_name,
        store_name,
        txn,
        IndexedDBKeyType::String("book-1".to_string()),
    );
    let commit_result = commit_transaction(&ctx, db_name, txn);
    let lookup_msg = recv_callback_timeout(&lookup, "get preserved item reply").unwrap();
    mark_request_handled(&ctx, db_name, txn, 1);
    let commit_msg = recv_callback_timeout(&commit_result, "commit reply");
    assert_eq!(lookup_msg, Some(b"Moby Dick".to_vec()));
    assert!(commit_msg.result.is_ok());
    finish_transaction(&ctx, db_name, txn);

    close_database(&ctx, connection_id, db_name);
    ctx.shutdown();
}

#[test]
fn test_indexeddb_cross_type_key_sort_order() {
    let ctx = IndexedDbTestContext::new();
    let db_name = "indexeddb-sort-order";
    let store_name = "items";
    let connection_id =
        expect_upgrade_and_initialize_database(&ctx, db_name, store_name, "by_author", None);

    let txn = create_transaction(
        &ctx,
        db_name,
        IndexedDBTxnMode::Readwrite,
        vec![store_name.to_string()],
    );
    let mut receivers = Vec::new();
    for (request_id, key, value) in [
        (1, IndexedDBKeyType::Number(1.0), b"number".to_vec()),
        (2, IndexedDBKeyType::Date(1.0), b"date".to_vec()),
        (
            3,
            IndexedDBKeyType::String("1".to_string()),
            b"string".to_vec(),
        ),
        (4, IndexedDBKeyType::Binary(vec![1]), b"binary".to_vec()),
        (
            5,
            IndexedDBKeyType::Array(vec![IndexedDBKeyType::Number(1.0)]),
            b"array".to_vec(),
        ),
    ] {
        receivers.push((
            request_id,
            put_item_request(
                &ctx,
                db_name,
                store_name,
                txn,
                request_id,
                Some(key),
                value,
                true,
            ),
        ));
    }
    let commit_result = commit_transaction(&ctx, db_name, txn);
    for (request_id, receiver) in receivers {
        let result = recv_callback_timeout(&receiver, "sorted put reply");
        assert!(result.is_ok(), "request {request_id} should succeed");
        mark_request_handled(&ctx, db_name, txn, request_id);
    }
    let commit_msg = recv_callback_timeout(&commit_result, "sorted commit reply");
    assert!(commit_msg.result.is_ok());
    finish_transaction(&ctx, db_name, txn);

    let txn = create_transaction(
        &ctx,
        db_name,
        IndexedDBTxnMode::Readonly,
        vec![store_name.to_string()],
    );
    let keys = get_all_keys_request(
        &ctx,
        db_name,
        store_name,
        txn,
        IndexedDBKeyRange::default(),
        1,
    );
    let commit_result = commit_transaction(&ctx, db_name, txn);
    let keys = recv_callback_timeout(&keys, "sorted keys reply").unwrap();
    mark_request_handled(&ctx, db_name, txn, 1);
    let commit_msg = recv_callback_timeout(&commit_result, "sorted read commit reply");
    assert!(commit_msg.result.is_ok());
    finish_transaction(&ctx, db_name, txn);

    assert_eq!(
        keys,
        vec![
            IndexedDBKeyType::Number(1.0),
            IndexedDBKeyType::Date(1.0),
            IndexedDBKeyType::String("1".to_string()),
            IndexedDBKeyType::Binary(vec![1]),
            IndexedDBKeyType::Array(vec![IndexedDBKeyType::Number(1.0)]),
        ]
    );

    close_database(&ctx, connection_id, db_name);
    ctx.shutdown();
}

#[test]
fn test_indexeddb_delete_item_range_respects_open_bounds() {
    let ctx = IndexedDbTestContext::new();
    let db_name = "indexeddb-open-bounds";
    let store_name = "items";
    let connection_id =
        expect_upgrade_and_initialize_database(&ctx, db_name, store_name, "by_author", None);

    fn remaining_keys_after_delete(
        ctx: &IndexedDbTestContext,
        db_name: &str,
        store_name: &str,
        lower: i32,
        upper: i32,
        lower_open: bool,
        upper_open: bool,
    ) -> Vec<i32> {
        let txn = create_transaction(
            ctx,
            db_name,
            IndexedDBTxnMode::Readwrite,
            vec![store_name.to_string()],
        );
        let mut receivers = Vec::new();
        for key in 1..=10 {
            receivers.push((
                key,
                put_item_request(
                    ctx,
                    db_name,
                    store_name,
                    txn,
                    key as u64,
                    Some(IndexedDBKeyType::Number(key as f64)),
                    vec![key as u8],
                    true,
                ),
            ));
        }
        let commit_result = commit_transaction(ctx, db_name, txn);
        for (request_id, receiver) in receivers {
            let result = recv_callback_timeout(&receiver, "seed put reply");
            assert!(result.is_ok(), "seed request {request_id} should succeed");
            mark_request_handled(ctx, db_name, txn, request_id as u64);
        }
        let commit_msg = recv_callback_timeout(&commit_result, "seed commit reply");
        assert!(commit_msg.result.is_ok());
        finish_transaction(ctx, db_name, txn);

        let txn = create_transaction(
            ctx,
            db_name,
            IndexedDBTxnMode::Readwrite,
            vec![store_name.to_string()],
        );
        let delete = remove_item_request(
            ctx,
            db_name,
            store_name,
            txn,
            IndexedDBKeyRange::new(
                Some(IndexedDBKeyType::Number(lower as f64)),
                Some(IndexedDBKeyType::Number(upper as f64)),
                lower_open,
                upper_open,
            ),
        );
        let commit_result = commit_transaction(ctx, db_name, txn);
        let delete_msg = recv_callback_timeout(&delete, "range delete reply");
        assert!(delete_msg.is_ok());
        mark_request_handled(ctx, db_name, txn, 1);
        let commit_msg = recv_callback_timeout(&commit_result, "range delete commit reply");
        assert!(commit_msg.result.is_ok());
        finish_transaction(ctx, db_name, txn);

        let txn = create_transaction(
            ctx,
            db_name,
            IndexedDBTxnMode::Readonly,
            vec![store_name.to_string()],
        );
        let keys = get_all_keys_request(
            ctx,
            db_name,
            store_name,
            txn,
            IndexedDBKeyRange::default(),
            1,
        );
        let commit_result = commit_transaction(ctx, db_name, txn);
        let keys = recv_callback_timeout(&keys, "remaining keys reply").unwrap();
        mark_request_handled(ctx, db_name, txn, 1);
        let commit_msg = recv_callback_timeout(&commit_result, "remaining keys commit reply");
        assert!(commit_msg.result.is_ok());
        finish_transaction(ctx, db_name, txn);

        keys.into_iter()
            .map(|key| match key {
                IndexedDBKeyType::Number(number) => number as i32,
                other => panic!("Expected numeric key, got {other:?}"),
            })
            .collect()
    }

    assert_eq!(
        remaining_keys_after_delete(&ctx, db_name, store_name, 3, 8, false, false),
        vec![1, 2, 9, 10]
    );
    assert_eq!(
        remaining_keys_after_delete(&ctx, db_name, store_name, 3, 8, true, false),
        vec![1, 2, 3, 9, 10]
    );
    assert_eq!(
        remaining_keys_after_delete(&ctx, db_name, store_name, 3, 8, false, true),
        vec![1, 2, 8, 9, 10]
    );
    assert_eq!(
        remaining_keys_after_delete(&ctx, db_name, store_name, 3, 8, true, true),
        vec![1, 2, 3, 8, 9, 10]
    );

    close_database(&ctx, connection_id, db_name);
    ctx.shutdown();
}

#[test]
fn test_indexeddb_auto_increment_assigns_sequential_keys() {
    let ctx = IndexedDbTestContext::new();
    let db_name = "indexeddb-auto-increment";
    let store_name = "items";

    let receiver = open_database(&ctx, db_name, Some(1));
    let connection_id = loop {
        match recv_callback_timeout(&receiver, "auto-increment open reply") {
            ConnectionMsg::Upgrade { transaction, .. } => {
                create_object_store(&ctx, db_name, store_name, transaction, None, true);
                commit_upgrade_transaction(&ctx, db_name, transaction);
            },
            ConnectionMsg::Connection { id, upgraded, .. } => {
                assert!(upgraded);
                break id;
            },
            other => panic!("unexpected auto-increment message: {other:?}"),
        }
    };

    let txn = create_transaction(
        &ctx,
        db_name,
        IndexedDBTxnMode::Readwrite,
        vec![store_name.to_string()],
    );
    let first = put_item_request(
        &ctx,
        db_name,
        store_name,
        txn,
        1,
        None,
        b"first".to_vec(),
        true,
    );
    let second = put_item_request(
        &ctx,
        db_name,
        store_name,
        txn,
        2,
        None,
        b"second".to_vec(),
        true,
    );
    let commit_result = commit_transaction(&ctx, db_name, txn);
    let first_msg = recv_callback_timeout(&first, "first auto-increment put reply").unwrap();
    let second_msg = recv_callback_timeout(&second, "second auto-increment put reply").unwrap();
    mark_request_handled(&ctx, db_name, txn, 1);
    mark_request_handled(&ctx, db_name, txn, 2);
    let commit_msg = recv_callback_timeout(&commit_result, "auto-increment commit reply");
    assert_eq!(first_msg, PutItemResult::Key(IndexedDBKeyType::Number(1.0)));
    assert_eq!(
        second_msg,
        PutItemResult::Key(IndexedDBKeyType::Number(2.0))
    );
    assert!(commit_msg.result.is_ok());
    finish_transaction(&ctx, db_name, txn);

    let txn = create_transaction(
        &ctx,
        db_name,
        IndexedDBTxnMode::Readonly,
        vec![store_name.to_string()],
    );
    let keys = get_all_keys_request(
        &ctx,
        db_name,
        store_name,
        txn,
        IndexedDBKeyRange::default(),
        1,
    );
    let commit_result = commit_transaction(&ctx, db_name, txn);
    let keys = recv_callback_timeout(&keys, "auto-increment keys reply").unwrap();
    mark_request_handled(&ctx, db_name, txn, 1);
    let commit_msg = recv_callback_timeout(&commit_result, "auto-increment read commit reply");
    assert!(commit_msg.result.is_ok());
    finish_transaction(&ctx, db_name, txn);

    assert_eq!(
        keys,
        vec![IndexedDBKeyType::Number(1.0), IndexedDBKeyType::Number(2.0),]
    );

    close_database(&ctx, connection_id, db_name);
    ctx.shutdown();
}

#[test]
fn test_indexeddb_batch_commit_failure_surfaces_an_error() {
    let ctx = IndexedDbTestContext::new();
    let db_name = "indexeddb-batch-failure";
    let store_name = "items";
    let connection_id =
        expect_upgrade_and_initialize_database(&ctx, db_name, store_name, "by_author", None);

    let txn = create_transaction(
        &ctx,
        db_name,
        IndexedDBTxnMode::Readwrite,
        vec![store_name.to_string()],
    );
    let failing = put_item_request(
        &ctx,
        db_name,
        store_name,
        txn,
        1,
        None,
        b"missing key".to_vec(),
        true,
    );
    let commit_result = commit_transaction(&ctx, db_name, txn);
    let failing_msg = recv_callback_timeout(&failing, "missing key batch put reply");
    assert!(failing_msg.is_err());
    mark_request_handled(&ctx, db_name, txn, 1);
    let _ = recv_callback_timeout(&commit_result, "batch commit reply");
    finish_transaction(&ctx, db_name, txn);

    close_database(&ctx, connection_id, db_name);
    ctx.shutdown();
}

#[test]
fn test_indexeddb_index_reads_sort_and_update_with_record_changes() {
    let ctx = IndexedDbTestContext::new();
    let db_name = "indexeddb-index-reads";
    let store_name = "books";
    let index_name = "by_author";
    let connection_id = expect_upgrade_and_initialize_database(
        &ctx,
        db_name,
        store_name,
        index_name,
        Some(KeyPath::String("id".to_string())),
    );

    let txn = create_transaction(
        &ctx,
        db_name,
        IndexedDBTxnMode::Readwrite,
        vec![store_name.to_string()],
    );
    for (request_id, key, author, value) in [
        (1, "book-b", "Zoe", b"book-b".to_vec()),
        (2, "book-a", "Alice", b"book-a".to_vec()),
        (3, "book-c", "Alice", b"book-c".to_vec()),
    ] {
        let put = put_item_with_indexes_request(
            &ctx,
            db_name,
            store_name,
            txn,
            request_id,
            IndexedDBKeyType::String(key.to_string()),
            value,
            vec![IndexedDBIndexEntry {
                index_name: index_name.to_string(),
                keys: vec![IndexedDBKeyType::String(author.to_string())],
            }],
        );
        let result = recv_callback_timeout(&put, "index seed put reply");
        assert!(result.is_ok(), "seed request {request_id} should succeed");
        mark_request_handled(&ctx, db_name, txn, request_id);
    }
    let commit_result = commit_transaction(&ctx, db_name, txn);
    assert!(
        recv_callback_timeout(&commit_result, "index seed commit reply")
            .result
            .is_ok()
    );
    finish_transaction(&ctx, db_name, txn);

    let txn = create_transaction(
        &ctx,
        db_name,
        IndexedDBTxnMode::Readonly,
        vec![store_name.to_string()],
    );
    let get_all_keys = {
        let (sender, receiver) = make_profile_callback();
        GenericSend::send(
            &ctx.private_threads,
            IndexedDBThreadMsg::Async(
                ctx.origin.clone(),
                db_name.to_string(),
                store_name.to_string(),
                txn,
                1,
                IndexedDBTxnMode::Readonly,
                AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetAllKeys {
                    callback: sender,
                    key_range: IndexedDBKeyRange::default(),
                    count: None,
                    index_name: Some(index_name.to_string()),
                }),
            ),
        )
        .unwrap();
        receiver
    };
    let get_all_items = {
        let (sender, receiver) = make_profile_callback();
        GenericSend::send(
            &ctx.private_threads,
            IndexedDBThreadMsg::Async(
                ctx.origin.clone(),
                db_name.to_string(),
                store_name.to_string(),
                txn,
                2,
                IndexedDBTxnMode::Readonly,
                AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetAllItems {
                    callback: sender,
                    key_range: IndexedDBKeyRange::default(),
                    count: None,
                    index_name: Some(index_name.to_string()),
                }),
            ),
        )
        .unwrap();
        receiver
    };
    let get_key = {
        let (sender, receiver) = make_profile_callback();
        GenericSend::send(
            &ctx.private_threads,
            IndexedDBThreadMsg::Async(
                ctx.origin.clone(),
                db_name.to_string(),
                store_name.to_string(),
                txn,
                3,
                IndexedDBTxnMode::Readonly,
                AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetKey {
                    callback: sender,
                    key_range: IndexedDBKeyRange::only(IndexedDBKeyType::String(
                        "Alice".to_string(),
                    )),
                    index_name: Some(index_name.to_string()),
                }),
            ),
        )
        .unwrap();
        receiver
    };
    let get_item = {
        let (sender, receiver) = make_profile_callback();
        GenericSend::send(
            &ctx.private_threads,
            IndexedDBThreadMsg::Async(
                ctx.origin.clone(),
                db_name.to_string(),
                store_name.to_string(),
                txn,
                4,
                IndexedDBTxnMode::Readonly,
                AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetItem {
                    callback: sender,
                    key_range: IndexedDBKeyRange::only(IndexedDBKeyType::String(
                        "Alice".to_string(),
                    )),
                    index_name: Some(index_name.to_string()),
                }),
            ),
        )
        .unwrap();
        receiver
    };
    let count = {
        let (sender, receiver) = make_profile_callback();
        GenericSend::send(
            &ctx.private_threads,
            IndexedDBThreadMsg::Async(
                ctx.origin.clone(),
                db_name.to_string(),
                store_name.to_string(),
                txn,
                5,
                IndexedDBTxnMode::Readonly,
                AsyncOperation::ReadOnly(AsyncReadOnlyOperation::Count {
                    callback: sender,
                    key_range: IndexedDBKeyRange::default(),
                    index_name: Some(index_name.to_string()),
                }),
            ),
        )
        .unwrap();
        receiver
    };
    let commit_result = commit_transaction(&ctx, db_name, txn);
    let keys = recv_callback_timeout(&get_all_keys, "index getAllKeys reply")
        .expect("index getAllKeys should succeed");
    let items = recv_callback_timeout(&get_all_items, "index getAll reply")
        .expect("index getAll should succeed");
    let key =
        recv_callback_timeout(&get_key, "index getKey reply").expect("index getKey should succeed");
    let item =
        recv_callback_timeout(&get_item, "index get reply").expect("index get should succeed");
    let count =
        recv_callback_timeout(&count, "index count reply").expect("index count should succeed");
    for request_id in 1..=5 {
        mark_request_handled(&ctx, db_name, txn, request_id);
    }
    assert!(
        recv_callback_timeout(&commit_result, "index read commit reply")
            .result
            .is_ok()
    );
    finish_transaction(&ctx, db_name, txn);

    assert_eq!(
        keys,
        vec![
            IndexedDBKeyType::String("book-a".to_string()),
            IndexedDBKeyType::String("book-c".to_string()),
            IndexedDBKeyType::String("book-b".to_string()),
        ]
    );
    assert_eq!(
        items,
        vec![b"book-a".to_vec(), b"book-c".to_vec(), b"book-b".to_vec()]
    );
    assert_eq!(key, Some(IndexedDBKeyType::String("book-a".to_string())));
    assert_eq!(item, Some(b"book-a".to_vec()));
    assert_eq!(count, 3);

    let txn = create_transaction(
        &ctx,
        db_name,
        IndexedDBTxnMode::Readwrite,
        vec![store_name.to_string()],
    );
    let remove = remove_item(
        &ctx,
        db_name,
        store_name,
        txn,
        IndexedDBKeyType::String("book-a".to_string()),
    );
    let commit_result = commit_transaction(&ctx, db_name, txn);
    recv_callback_timeout(&remove, "index delete reply").expect("index delete should succeed");
    mark_request_handled(&ctx, db_name, txn, 1);
    assert!(
        recv_callback_timeout(&commit_result, "index delete commit reply")
            .result
            .is_ok()
    );
    finish_transaction(&ctx, db_name, txn);

    let txn = create_transaction(
        &ctx,
        db_name,
        IndexedDBTxnMode::Readonly,
        vec![store_name.to_string()],
    );
    let count = {
        let (sender, receiver) = make_profile_callback();
        GenericSend::send(
            &ctx.private_threads,
            IndexedDBThreadMsg::Async(
                ctx.origin.clone(),
                db_name.to_string(),
                store_name.to_string(),
                txn,
                1,
                IndexedDBTxnMode::Readonly,
                AsyncOperation::ReadOnly(AsyncReadOnlyOperation::Count {
                    callback: sender,
                    key_range: IndexedDBKeyRange::default(),
                    index_name: Some(index_name.to_string()),
                }),
            ),
        )
        .unwrap();
        receiver
    };
    let commit_result = commit_transaction(&ctx, db_name, txn);
    let count = recv_callback_timeout(&count, "index count after delete reply")
        .expect("index count after delete should succeed");
    mark_request_handled(&ctx, db_name, txn, 1);
    assert!(
        recv_callback_timeout(&commit_result, "index count after delete commit reply")
            .result
            .is_ok()
    );
    finish_transaction(&ctx, db_name, txn);
    assert_eq!(count, 2);

    close_database(&ctx, connection_id, db_name);
    ctx.shutdown();
}

#[test]
fn test_indexeddb_index_get_all_unique_directions_keep_scan_first_record() {
    let ctx = IndexedDbTestContext::new();
    let db_name = "indexeddb-index-get-all-unique-directions";
    let store_name = "books";
    let index_name = "by_author";
    let connection_id = expect_upgrade_and_initialize_database(
        &ctx,
        db_name,
        store_name,
        index_name,
        Some(KeyPath::String("id".to_string())),
    );

    let txn = create_transaction(
        &ctx,
        db_name,
        IndexedDBTxnMode::Readwrite,
        vec![store_name.to_string()],
    );
    for (request_id, key, author) in [
        (1, "book-a", "Alice"),
        (2, "book-b", "Alice"),
        (3, "book-c", "Bob"),
    ] {
        let put = put_item_with_indexes_request(
            &ctx,
            db_name,
            store_name,
            txn,
            request_id,
            IndexedDBKeyType::String(key.to_string()),
            key.as_bytes().to_vec(),
            vec![IndexedDBIndexEntry {
                index_name: index_name.to_string(),
                keys: vec![IndexedDBKeyType::String(author.to_string())],
            }],
        );
        recv_callback_timeout(&put, "unique direction seed put reply")
            .expect("unique direction seed put should succeed");
        mark_request_handled(&ctx, db_name, txn, request_id);
    }
    let commit_result = commit_transaction(&ctx, db_name, txn);
    assert!(
        recv_callback_timeout(&commit_result, "unique direction seed commit reply")
            .result
            .is_ok()
    );
    finish_transaction(&ctx, db_name, txn);

    let txn = create_transaction(
        &ctx,
        db_name,
        IndexedDBTxnMode::Readonly,
        vec![store_name.to_string()],
    );
    let next_unique = get_all_records_for_index_request(
        &ctx,
        db_name,
        store_name,
        index_name,
        txn,
        IndexedDBKeyRange::default(),
        IndexedDBGetAllDirection::NextUnique,
        None,
        1,
    );
    let prev_unique = get_all_records_for_index_request(
        &ctx,
        db_name,
        store_name,
        index_name,
        txn,
        IndexedDBKeyRange::default(),
        IndexedDBGetAllDirection::PrevUnique,
        None,
        2,
    );
    let commit_result = commit_transaction(&ctx, db_name, txn);
    let next_unique =
        recv_callback_timeout(&next_unique, "nextunique reply").expect("nextunique should succeed");
    let prev_unique =
        recv_callback_timeout(&prev_unique, "prevunique reply").expect("prevunique should succeed");
    mark_request_handled(&ctx, db_name, txn, 1);
    mark_request_handled(&ctx, db_name, txn, 2);
    assert!(
        recv_callback_timeout(&commit_result, "unique direction read commit reply")
            .result
            .is_ok()
    );
    finish_transaction(&ctx, db_name, txn);

    let primary_keys = |result: IndexedDBGetAllResult| {
        let IndexedDBGetAllResult::Records(records) = result else {
            panic!("expected records");
        };
        records
            .into_iter()
            .map(|record| record.primary_key)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        primary_keys(next_unique),
        vec![
            IndexedDBKeyType::String("book-a".to_string()),
            IndexedDBKeyType::String("book-c".to_string()),
        ]
    );
    assert_eq!(
        primary_keys(prev_unique),
        vec![
            IndexedDBKeyType::String("book-c".to_string()),
            IndexedDBKeyType::String("book-a".to_string()),
        ]
    );

    let txn = create_transaction(
        &ctx,
        db_name,
        IndexedDBTxnMode::Readonly,
        vec![store_name.to_string()],
    );
    let zero_count = get_all_records_for_index_request(
        &ctx,
        db_name,
        store_name,
        index_name,
        txn,
        IndexedDBKeyRange::default(),
        IndexedDBGetAllDirection::Next,
        Some(0),
        3,
    );
    let commit_result = commit_transaction(&ctx, db_name, txn);
    let zero_count =
        recv_callback_timeout(&zero_count, "zero count reply").expect("zero count should succeed");
    mark_request_handled(&ctx, db_name, txn, 3);
    assert!(
        recv_callback_timeout(&commit_result, "zero count read commit reply")
            .result
            .is_ok()
    );
    finish_transaction(&ctx, db_name, txn);

    let IndexedDBGetAllResult::Records(records) = zero_count else {
        panic!("expected records");
    };
    assert_eq!(
        records
            .into_iter()
            .map(|record| record.primary_key)
            .collect::<Vec<_>>(),
        vec![
            IndexedDBKeyType::String("book-a".to_string()),
            IndexedDBKeyType::String("book-b".to_string()),
            IndexedDBKeyType::String("book-c".to_string()),
        ]
    );

    close_database(&ctx, connection_id, db_name);
    ctx.shutdown();
}

#[test]
fn test_indexeddb_index_get_all_keys_returns_primary_keys() {
    let ctx = IndexedDbTestContext::new();
    let db_name = "indexeddb-index-get-all-keys";
    let store_name = "books";
    let index_name = "by_author";
    let connection_id = expect_upgrade_and_initialize_database(
        &ctx,
        db_name,
        store_name,
        index_name,
        Some(KeyPath::String("id".to_string())),
    );

    let txn = create_transaction(
        &ctx,
        db_name,
        IndexedDBTxnMode::Readwrite,
        vec![store_name.to_string()],
    );
    for (request_id, key, author) in [
        (1, "book-a", "Alice"),
        (2, "book-b", "Alice"),
        (3, "book-c", "Bob"),
    ] {
        let put = put_item_with_indexes_request(
            &ctx,
            db_name,
            store_name,
            txn,
            request_id,
            IndexedDBKeyType::String(key.to_string()),
            key.as_bytes().to_vec(),
            vec![IndexedDBIndexEntry {
                index_name: index_name.to_string(),
                keys: vec![IndexedDBKeyType::String(author.to_string())],
            }],
        );
        recv_callback_timeout(&put, "index keys seed put reply")
            .expect("index keys seed put should succeed");
        mark_request_handled(&ctx, db_name, txn, request_id);
    }
    let commit_result = commit_transaction(&ctx, db_name, txn);
    assert!(
        recv_callback_timeout(&commit_result, "index keys seed commit reply")
            .result
            .is_ok()
    );
    finish_transaction(&ctx, db_name, txn);

    let txn = create_transaction(
        &ctx,
        db_name,
        IndexedDBTxnMode::Readonly,
        vec![store_name.to_string()],
    );
    let keys = get_all_keys_for_index_request(
        &ctx,
        db_name,
        store_name,
        index_name,
        txn,
        IndexedDBKeyRange::default(),
        1,
    );
    let records = get_all_records_for_index_request(
        &ctx,
        db_name,
        store_name,
        index_name,
        txn,
        IndexedDBKeyRange::default(),
        IndexedDBGetAllDirection::Next,
        None,
        2,
    );
    let records_keys = get_all_keys_records_request(&ctx, db_name, store_name, index_name, txn, 3);
    let commit_result = commit_transaction(&ctx, db_name, txn);
    let keys = recv_callback_timeout(&keys, "index getAllKeys reply")
        .expect("index getAllKeys should succeed");
    let records = recv_callback_timeout(&records, "index getAllRecords reply")
        .expect("index getAllRecords should succeed");
    let records_keys = recv_callback_timeout(&records_keys, "index getAllKeys records reply")
        .expect("index getAllKeys records should succeed");
    mark_request_handled(&ctx, db_name, txn, 1);
    mark_request_handled(&ctx, db_name, txn, 2);
    mark_request_handled(&ctx, db_name, txn, 3);
    assert!(
        recv_callback_timeout(&commit_result, "index getAllKeys read commit reply")
            .result
            .is_ok()
    );
    finish_transaction(&ctx, db_name, txn);

    // <https://w3c.github.io/IndexedDB/#dom-idbindex-getallkeys>
    // getAllKeys() returns the primary key for each index entry.
    assert_eq!(
        keys,
        vec![
            IndexedDBKeyType::String("book-a".to_string()),
            IndexedDBKeyType::String("book-b".to_string()),
            IndexedDBKeyType::String("book-c".to_string()),
        ]
    );
    let IndexedDBGetAllResult::Keys(records_keys) = records_keys else {
        panic!("expected keys");
    };
    assert_eq!(
        records_keys,
        vec![
            IndexedDBKeyType::String("book-a".to_string()),
            IndexedDBKeyType::String("book-b".to_string()),
            IndexedDBKeyType::String("book-c".to_string()),
        ]
    );

    let IndexedDBGetAllResult::Records(records) = records else {
        panic!("expected records");
    };
    assert_eq!(
        records
            .into_iter()
            .map(|record| (record.key, record.primary_key))
            .collect::<Vec<_>>(),
        vec![
            (
                IndexedDBKeyType::String("Alice".to_string()),
                IndexedDBKeyType::String("book-a".to_string()),
            ),
            (
                IndexedDBKeyType::String("Alice".to_string()),
                IndexedDBKeyType::String("book-b".to_string()),
            ),
            (
                IndexedDBKeyType::String("Bob".to_string()),
                IndexedDBKeyType::String("book-c".to_string()),
            ),
        ]
    );

    close_database(&ctx, connection_id, db_name);
    ctx.shutdown();
}

#[test]
fn test_indexeddb_unique_index_constraint_aborts_upgrade() {
    let ctx = IndexedDbTestContext::new();
    let db_name = "indexeddb-unique-index";
    let store_name = "items";
    let connection_id = expect_upgrade_and_initialize_database(
        &ctx,
        db_name,
        store_name,
        "initial_index",
        Some(KeyPath::String("id".to_string())),
    );

    let txn = create_transaction(
        &ctx,
        db_name,
        IndexedDBTxnMode::Readwrite,
        vec![store_name.to_string()],
    );
    let first = put_item(
        &ctx,
        db_name,
        store_name,
        txn,
        IndexedDBKeyType::String("one".to_string()),
        b"first".to_vec(),
    );
    let commit_result = commit_transaction(&ctx, db_name, txn);
    assert!(
        recv_callback_timeout(&first, "unique index seed reply")
            .expect("unique index seed should succeed") ==
            PutItemResult::Key(IndexedDBKeyType::String("one".to_string()))
    );
    mark_request_handled(&ctx, db_name, txn, 1);
    assert!(
        recv_callback_timeout(&commit_result, "unique index seed commit reply")
            .result
            .is_ok()
    );
    finish_transaction(&ctx, db_name, txn);

    let txn = create_transaction(
        &ctx,
        db_name,
        IndexedDBTxnMode::Readwrite,
        vec![store_name.to_string()],
    );
    let second = put_item(
        &ctx,
        db_name,
        store_name,
        txn,
        IndexedDBKeyType::String("two".to_string()),
        b"second".to_vec(),
    );
    let commit_result = commit_transaction(&ctx, db_name, txn);
    assert!(
        recv_callback_timeout(&second, "unique index second seed reply")
            .expect("unique index second seed should succeed") ==
            PutItemResult::Key(IndexedDBKeyType::String("two".to_string()))
    );
    mark_request_handled(&ctx, db_name, txn, 1);
    assert!(
        recv_callback_timeout(&commit_result, "unique index second seed commit reply")
            .result
            .is_ok()
    );
    finish_transaction(&ctx, db_name, txn);
    close_database(&ctx, connection_id, db_name);

    let receiver = open_database(&ctx, db_name, Some(2));
    let aborted = loop {
        match recv_callback_timeout(&receiver, "unique index upgrade reply") {
            ConnectionMsg::Upgrade { transaction, .. } => {
                let create_index = create_index_with_entries(
                    &ctx,
                    db_name,
                    store_name,
                    transaction,
                    "by_value",
                    KeyPath::String("value".to_string()),
                    true,
                    false,
                    vec![
                        IndexedDBIndexBackfillEntry {
                            object_data_key: IndexedDBKeyType::String("one".to_string()),
                            keys: vec![IndexedDBKeyType::String("duplicate".to_string())],
                        },
                        IndexedDBIndexBackfillEntry {
                            object_data_key: IndexedDBKeyType::String("two".to_string()),
                            keys: vec![IndexedDBKeyType::String("duplicate".to_string())],
                        },
                    ],
                );
                let error = recv_callback_timeout(&create_index, "unique index conflict reply");
                assert_eq!(error, BackendError::Constraint);
                abort_upgrade_transaction(&ctx, db_name, transaction);
            },
            ConnectionMsg::AbortError { .. } => break true,
            ConnectionMsg::TxnMaybeCommit { .. } => continue,
            ConnectionMsg::Connection { .. } => {
                panic!("unique index conflict must abort the upgrade")
            },
            other => panic!("unexpected unique index open message: {other:?}"),
        }
    };
    assert!(aborted, "unique index conflict must abort the upgrade");
    assert_eq!(get_version(&ctx, db_name), 1);

    ctx.shutdown();
}

#[test]
fn test_indexeddb_multi_entry_index_updates_and_clear() {
    let ctx = IndexedDbTestContext::new();
    let db_name = "indexeddb-multi-entry";
    let store_name = "items";
    let index_name = "by_tag";
    let connection_id = expect_upgrade_and_initialize_database_with_index(
        &ctx,
        db_name,
        store_name,
        index_name,
        KeyPath::String("tags".to_string()),
        false,
        true,
        None,
    );

    let txn = create_transaction(
        &ctx,
        db_name,
        IndexedDBTxnMode::Readwrite,
        vec![store_name.to_string()],
    );
    let put = put_item_with_indexes_request(
        &ctx,
        db_name,
        store_name,
        txn,
        1,
        IndexedDBKeyType::Number(1.0),
        b"first".to_vec(),
        vec![IndexedDBIndexEntry {
            index_name: index_name.to_string(),
            keys: vec![
                IndexedDBKeyType::String("red".to_string()),
                IndexedDBKeyType::String("blue".to_string()),
                IndexedDBKeyType::String("red".to_string()),
            ],
        }],
    );
    let commit_result = commit_transaction(&ctx, db_name, txn);
    recv_callback_timeout(&put, "multiEntry seed put reply")
        .expect("multiEntry seed put should succeed");
    mark_request_handled(&ctx, db_name, txn, 1);
    assert!(
        recv_callback_timeout(&commit_result, "multiEntry seed commit reply")
            .result
            .is_ok()
    );
    finish_transaction(&ctx, db_name, txn);

    let txn = create_transaction(
        &ctx,
        db_name,
        IndexedDBTxnMode::Readonly,
        vec![store_name.to_string()],
    );
    let blue_keys = get_all_keys_for_index_request(
        &ctx,
        db_name,
        store_name,
        index_name,
        txn,
        IndexedDBKeyRange::only(IndexedDBKeyType::String("blue".to_string())),
        1,
    );
    let blue_items = get_all_items_for_index_request(
        &ctx,
        db_name,
        store_name,
        index_name,
        txn,
        IndexedDBKeyRange::only(IndexedDBKeyType::String("blue".to_string())),
        2,
    );
    let count = count_index_request(
        &ctx,
        db_name,
        store_name,
        index_name,
        txn,
        IndexedDBKeyRange::default(),
        3,
    );
    let commit_result = commit_transaction(&ctx, db_name, txn);
    let blue_keys = recv_callback_timeout(&blue_keys, "multiEntry keys reply")
        .expect("multiEntry keys should succeed");
    let blue_items = recv_callback_timeout(&blue_items, "multiEntry items reply")
        .expect("multiEntry items should succeed");
    let count = recv_callback_timeout(&count, "multiEntry count reply")
        .expect("multiEntry count should succeed");
    for request_id in 1..=3 {
        mark_request_handled(&ctx, db_name, txn, request_id);
    }
    assert!(
        recv_callback_timeout(&commit_result, "multiEntry read commit reply")
            .result
            .is_ok()
    );
    finish_transaction(&ctx, db_name, txn);

    assert_eq!(blue_keys, vec![IndexedDBKeyType::Number(1.0)]);
    assert_eq!(blue_items, vec![b"first".to_vec()]);
    assert_eq!(count, 2);

    let txn = create_transaction(
        &ctx,
        db_name,
        IndexedDBTxnMode::Readwrite,
        vec![store_name.to_string()],
    );
    let put = put_item_with_indexes_request(
        &ctx,
        db_name,
        store_name,
        txn,
        1,
        IndexedDBKeyType::Number(1.0),
        b"updated".to_vec(),
        vec![IndexedDBIndexEntry {
            index_name: index_name.to_string(),
            keys: vec![IndexedDBKeyType::String("green".to_string())],
        }],
    );
    let commit_result = commit_transaction(&ctx, db_name, txn);
    recv_callback_timeout(&put, "multiEntry update put reply")
        .expect("multiEntry update put should succeed");
    mark_request_handled(&ctx, db_name, txn, 1);
    assert!(
        recv_callback_timeout(&commit_result, "multiEntry update commit reply")
            .result
            .is_ok()
    );
    finish_transaction(&ctx, db_name, txn);

    let txn = create_transaction(
        &ctx,
        db_name,
        IndexedDBTxnMode::Readonly,
        vec![store_name.to_string()],
    );
    let old_count = count_index_request(
        &ctx,
        db_name,
        store_name,
        index_name,
        txn,
        IndexedDBKeyRange::only(IndexedDBKeyType::String("blue".to_string())),
        1,
    );
    let green_items = get_all_items_for_index_request(
        &ctx,
        db_name,
        store_name,
        index_name,
        txn,
        IndexedDBKeyRange::only(IndexedDBKeyType::String("green".to_string())),
        2,
    );
    let commit_result = commit_transaction(&ctx, db_name, txn);
    let old_count = recv_callback_timeout(&old_count, "multiEntry old count reply")
        .expect("multiEntry old count should succeed");
    let green_items = recv_callback_timeout(&green_items, "multiEntry updated items reply")
        .expect("multiEntry updated items should succeed");
    mark_request_handled(&ctx, db_name, txn, 1);
    mark_request_handled(&ctx, db_name, txn, 2);
    assert!(
        recv_callback_timeout(&commit_result, "multiEntry updated read commit reply")
            .result
            .is_ok()
    );
    finish_transaction(&ctx, db_name, txn);

    assert_eq!(old_count, 0);
    assert_eq!(green_items, vec![b"updated".to_vec()]);

    let txn = create_transaction(
        &ctx,
        db_name,
        IndexedDBTxnMode::Readwrite,
        vec![store_name.to_string()],
    );
    let clear = clear_items(&ctx, db_name, store_name, txn);
    let commit_result = commit_transaction(&ctx, db_name, txn);
    recv_callback_timeout(&clear, "multiEntry clear reply")
        .expect("multiEntry clear should succeed");
    mark_request_handled(&ctx, db_name, txn, 1);
    assert!(
        recv_callback_timeout(&commit_result, "multiEntry clear commit reply")
            .result
            .is_ok()
    );
    finish_transaction(&ctx, db_name, txn);

    let txn = create_transaction(
        &ctx,
        db_name,
        IndexedDBTxnMode::Readonly,
        vec![store_name.to_string()],
    );
    let count = count_index_request(
        &ctx,
        db_name,
        store_name,
        index_name,
        txn,
        IndexedDBKeyRange::default(),
        1,
    );
    let commit_result = commit_transaction(&ctx, db_name, txn);
    let count = recv_callback_timeout(&count, "multiEntry count after clear reply")
        .expect("multiEntry count after clear should succeed");
    mark_request_handled(&ctx, db_name, txn, 1);
    assert!(
        recv_callback_timeout(&commit_result, "multiEntry clear read commit reply")
            .result
            .is_ok()
    );
    finish_transaction(&ctx, db_name, txn);

    assert_eq!(count, 0);

    close_database(&ctx, connection_id, db_name);
    ctx.shutdown();
}

#[test]
fn test_indexeddb_create_index_uses_backfill_entries() {
    let ctx = IndexedDbTestContext::new();
    let db_name = "indexeddb-create-index-backfill";
    let store_name = "items";
    let connection_id =
        expect_upgrade_and_initialize_database(&ctx, db_name, store_name, "initial_index", None);

    let txn = create_transaction(
        &ctx,
        db_name,
        IndexedDBTxnMode::Readwrite,
        vec![store_name.to_string()],
    );
    let put = put_item_with_indexes_request(
        &ctx,
        db_name,
        store_name,
        txn,
        1,
        IndexedDBKeyType::Number(1.0),
        b"first".to_vec(),
        Vec::new(),
    );
    let commit_result = commit_transaction(&ctx, db_name, txn);
    recv_callback_timeout(&put, "backfill seed put reply")
        .expect("backfill seed put should succeed");
    mark_request_handled(&ctx, db_name, txn, 1);
    assert!(
        recv_callback_timeout(&commit_result, "backfill seed commit reply")
            .result
            .is_ok()
    );
    finish_transaction(&ctx, db_name, txn);
    close_database(&ctx, connection_id, db_name);

    let receiver = open_database(&ctx, db_name, Some(2));
    let connection_id = loop {
        match recv_callback_timeout(&receiver, "backfill upgrade reply") {
            ConnectionMsg::Upgrade { transaction, .. } => {
                let create_index = create_index_with_entries(
                    &ctx,
                    db_name,
                    store_name,
                    transaction,
                    "by_tag",
                    KeyPath::String("tags".to_string()),
                    false,
                    true,
                    vec![IndexedDBIndexBackfillEntry {
                        object_data_key: IndexedDBKeyType::Number(1.0),
                        keys: vec![
                            IndexedDBKeyType::String("red".to_string()),
                            IndexedDBKeyType::String("blue".to_string()),
                        ],
                    }],
                );
                expect_no_schema_error(&create_index, "create index backfill");
                commit_upgrade_transaction(&ctx, db_name, transaction);
            },
            ConnectionMsg::Connection { id, upgraded, .. } => {
                assert!(upgraded);
                break id;
            },
            other => panic!("unexpected backfill upgrade message: {other:?}"),
        }
    };

    let txn = create_transaction(
        &ctx,
        db_name,
        IndexedDBTxnMode::Readonly,
        vec![store_name.to_string()],
    );
    let keys = get_all_keys_for_index_request(
        &ctx,
        db_name,
        store_name,
        "by_tag",
        txn,
        IndexedDBKeyRange::only(IndexedDBKeyType::String("red".to_string())),
        1,
    );
    let items = get_all_items_for_index_request(
        &ctx,
        db_name,
        store_name,
        "by_tag",
        txn,
        IndexedDBKeyRange::only(IndexedDBKeyType::String("blue".to_string())),
        2,
    );
    let commit_result = commit_transaction(&ctx, db_name, txn);
    let keys = recv_callback_timeout(&keys, "backfill index keys reply")
        .expect("backfill index keys should succeed");
    let items = recv_callback_timeout(&items, "backfill index items reply")
        .expect("backfill index items should succeed");
    mark_request_handled(&ctx, db_name, txn, 1);
    mark_request_handled(&ctx, db_name, txn, 2);
    assert!(
        recv_callback_timeout(&commit_result, "backfill read commit reply")
            .result
            .is_ok()
    );
    finish_transaction(&ctx, db_name, txn);

    assert_eq!(keys, vec![IndexedDBKeyType::Number(1.0)]);
    assert_eq!(items, vec![b"first".to_vec()]);

    close_database(&ctx, connection_id, db_name);
    ctx.shutdown();
}

#[test]
fn test_indexeddb_close_waits_for_active_transaction() {
    let ctx = IndexedDbTestContext::new();
    let db_name = "indexeddb-close-waits-transaction";
    let store_name = "items";
    let (connection_id, _initial_receiver) =
        open_database_with_initial_store(&ctx, db_name, store_name);

    let txn = create_transaction_for_connection(
        &ctx,
        db_name,
        Some(connection_id),
        IndexedDBTxnMode::Readwrite,
        vec![store_name.to_string()],
    );
    let put = put_item_request(
        &ctx,
        db_name,
        store_name,
        txn,
        1,
        Some(IndexedDBKeyType::String("key".to_string())),
        b"value".to_vec(),
        true,
    );
    recv_callback_timeout(&put, "close-wait put reply").expect("close-wait put should succeed");
    mark_request_handled(&ctx, db_name, txn, 1);

    close_database(&ctx, connection_id, db_name);

    let (_, mut upgrade_receiver) = open_database_with_id(&ctx, db_name, Some(2), Uuid::new_v4());
    match recv_event_timeout(
        &upgrade_receiver,
        "blocked event while the transaction keeps the connection open",
    ) {
        ConnectionMsg::Blocked {
            name,
            id: _,
            version,
            old_version,
        } => {
            assert_eq!(name, db_name);
            assert_eq!(version, Some(2));
            assert_eq!(old_version, 1);
        },
        other => panic!("unexpected first upgrade message: {other:?}"),
    }
    expect_no_event(
        &upgrade_receiver,
        "the blocked event is only dispatched once",
    );

    let commit_result = commit_transaction(&ctx, db_name, txn);
    assert!(
        recv_callback_timeout(&commit_result, "close-wait commit reply")
            .result
            .is_ok()
    );
    finish_transaction(&ctx, db_name, txn);

    match recv_event_timeout(
        &mut upgrade_receiver,
        "upgrade event after transaction finished",
    ) {
        ConnectionMsg::Upgrade {
            name,
            version,
            old_version,
            transaction,
            ..
        } => {
            assert_eq!(name, db_name);
            assert_eq!(version, 2);
            assert_eq!(old_version, 1);
            commit_upgrade_transaction(&ctx, db_name, transaction);
        },
        other => panic!("unexpected upgrade message: {other:?}"),
    }

    let connection_id =
        match recv_event_timeout(&mut upgrade_receiver, "connection after upgrade completion") {
            ConnectionMsg::Connection { id, upgraded, .. } => {
                assert!(upgraded);
                id
            },
            other => panic!("unexpected connection message: {other:?}"),
        };
    close_database(&ctx, connection_id, db_name);
    ctx.shutdown();
}

#[test]
fn test_indexeddb_delete_waits_for_active_transaction() {
    let ctx = IndexedDbTestContext::new();
    let db_name = "indexeddb-delete-waits-transaction";
    let store_name = "items";
    let (connection_id, initial_receiver) =
        open_database_with_initial_store(&ctx, db_name, store_name);

    let txn = create_transaction_for_connection(
        &ctx,
        db_name,
        Some(connection_id),
        IndexedDBTxnMode::Readwrite,
        vec![store_name.to_string()],
    );
    let put = put_item_request(
        &ctx,
        db_name,
        store_name,
        txn,
        1,
        Some(IndexedDBKeyType::String("key".to_string())),
        b"value".to_vec(),
        true,
    );
    recv_callback_timeout(&put, "delete-wait put reply").expect("delete-wait put should succeed");
    mark_request_handled(&ctx, db_name, txn, 1);

    let delete_request_id = Uuid::new_v4();
    let (delete_receiver, event_receiver) = delete_database(&ctx, delete_request_id, db_name);

    match recv_lifecycle_event(&initial_receiver, "delete versionchange event") {
        ConnectionMsg::VersionChange {
            name,
            id,
            version,
            old_version,
        } => {
            assert_eq!(name, db_name);
            assert_eq!(id, connection_id);
            assert_eq!(version, None);
            assert_eq!(old_version, 1);
        },
        other => panic!("unexpected first delete event: {other:?}"),
    }
    expect_no_delete_result(
        &delete_receiver,
        "the versionchange event has not completed",
    );

    notify_end_of_version_change(&ctx, delete_request_id, db_name, 1, connection_id);

    match recv_lifecycle_event(&event_receiver, "delete blocked event") {
        ConnectionMsg::Blocked {
            name,
            id,
            version,
            old_version,
        } => {
            assert_eq!(name, db_name);
            assert_eq!(id, delete_request_id);
            assert_eq!(version, None);
            assert_eq!(old_version, 1);
        },
        other => panic!("unexpected delete event after versionchange: {other:?}"),
    }
    expect_no_delete_result(
        &delete_receiver,
        "the connection still has an active transaction",
    );

    close_database(&ctx, connection_id, db_name);
    expect_no_event(&event_receiver, "the blocked event is only dispatched once");
    expect_no_delete_result(
        &delete_receiver,
        "close is pending on the active transaction",
    );

    finish_transaction(&ctx, db_name, txn);

    assert_eq!(
        recv_callback_timeout(&delete_receiver, "delete result after transaction finished"),
        Ok(1)
    );
    expect_no_event(&event_receiver, "the delete request completed");

    ctx.shutdown();
}

#[test]
fn test_indexeddb_close_before_versionchange_does_not_restart_upgrade() {
    let ctx = IndexedDbTestContext::new();
    let db_name = "indexeddb-close-before-versionchange";
    let store_name = "items";
    let (connection_id, initial_receiver) =
        open_database_with_initial_store(&ctx, db_name, store_name);

    let upgrade_request_id = Uuid::new_v4();
    let (_, upgrade_receiver) = open_database_with_id(&ctx, db_name, Some(2), upgrade_request_id);
    match recv_lifecycle_event(&initial_receiver, "upgrade versionchange event") {
        ConnectionMsg::VersionChange {
            name,
            id,
            version,
            old_version,
        } => {
            assert_eq!(name, db_name);
            assert_eq!(id, connection_id);
            assert_eq!(version, Some(2));
            assert_eq!(old_version, 1);
        },
        other => panic!("unexpected upgrade versionchange event: {other:?}"),
    }

    // The connection has no live transactions, so closing it also fulfills the
    // open request's wait for the pending versionchange callback.
    close_database(&ctx, connection_id, db_name);
    match recv_event_timeout(&upgrade_receiver, "upgrade after connection close") {
        ConnectionMsg::Upgrade {
            name,
            version,
            old_version,
            transaction,
            ..
        } => {
            assert_eq!(name, db_name);
            assert_eq!(version, 2);
            assert_eq!(old_version, 1);
            commit_upgrade_transaction(&ctx, db_name, transaction);
        },
        other => panic!("unexpected upgrade event after connection close: {other:?}"),
    }

    let connection_id = match recv_event_timeout(&upgrade_receiver, "upgraded connection") {
        ConnectionMsg::Connection { id, upgraded, .. } => {
            assert!(upgraded);
            id
        },
        other => panic!("unexpected upgrade completion event: {other:?}"),
    };

    // A late acknowledgement from the closed connection must not start a
    // second upgrade for the same open request.
    notify_end_of_version_change(&ctx, upgrade_request_id, db_name, 1, connection_id);
    expect_no_event(&upgrade_receiver, "late versionchange acknowledgement");

    close_database(&ctx, connection_id, db_name);
    ctx.shutdown();
}

#[test]
fn test_indexeddb_close_before_versionchange_completes_delete() {
    let ctx = IndexedDbTestContext::new();
    let db_name = "indexeddb-delete-close-before-versionchange";
    let store_name = "items";
    let (connection_id, initial_receiver) =
        open_database_with_initial_store(&ctx, db_name, store_name);

    let delete_request_id = Uuid::new_v4();
    let (delete_receiver, event_receiver) = delete_database(&ctx, delete_request_id, db_name);
    match recv_lifecycle_event(&initial_receiver, "delete versionchange event") {
        ConnectionMsg::VersionChange {
            name,
            id,
            version,
            old_version,
        } => {
            assert_eq!(name, db_name);
            assert_eq!(id, connection_id);
            assert_eq!(version, None);
            assert_eq!(old_version, 1);
        },
        other => panic!("unexpected delete versionchange event: {other:?}"),
    }

    close_database(&ctx, connection_id, db_name);
    assert_eq!(
        recv_callback_timeout(&delete_receiver, "delete after connection close"),
        Ok(1)
    );

    // The connection is gone, so the late callback is stale. It must neither
    // emit a second blocked event nor leave the delete request pending.
    notify_end_of_version_change(&ctx, delete_request_id, db_name, 1, connection_id);
    expect_no_event(&event_receiver, "late delete versionchange acknowledgement");

    ctx.shutdown();
}

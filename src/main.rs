//! Relate on an ESP32-S3: an in-memory smoke test, a LittleFS probe of the
//! filesystem behaviour Relate's store relies on, and a durable store test
//! (persistence across reboots, and the single-writer lock).
//!
//! Every check prints one `RESULT <name>: PASS|FAIL|INFO ...` line;
//! `--features bench` adds `BENCH` lines timing LittleFS operations.
//!
//! After the checks it serves the store over the USB serial console: one
//! request per line (plain Cypher, or `{"statement": ..., "parameters":
//! {...}}`), one reply per line, prefixed `@@` so a client can pick replies
//! out of the log output. `tools/cypher.py` is the Mac-side client.

use esp_idf_svc::sys;
use std::path::Path;

const MOUNT: &str = "/data";
const STORE: &str = "/data/graph";
/// Longest request line the serial server accepts.
const MAX_REQUEST_BYTES: u64 = 64 * 1024;

fn main() {
    // Required once so the ESP-IDF runtime patches link in.
    sys::link_patches();
    esp_idf_svc::log::EspLogger::initialize_default();

    log_heap("boot");

    // Threads this task spawns from here on (Relate's query worker)
    // get their stacks from PSRAM; internal RAM is ~300 KB in all.
    let cfg = sys::esp_pthread_cfg_t {
        // Default for threads spawned without an explicit size.
        stack_size: 16 * 1024,
        prio: 5,
        // Required: Relate spawns its 1 MiB query worker from the test
        // thread, and only an inherited config puts that stack in PSRAM
        // (otherwise it comes from ~290 KB of internal RAM and fails).
        inherit_cfg: true,
        thread_name: core::ptr::null(),
        pin_to_core: -1,
        stack_alloc_caps: sys::MALLOC_CAP_SPIRAM | sys::MALLOC_CAP_8BIT,
    };
    let err = unsafe { sys::esp_pthread_set_cfg(&cfg) };
    log::info!("esp_pthread_set_cfg -> {err}");

    // Writing internal flash disables the CPU cache, and ESP-IDF asserts
    // (s_task_stack_is_sane_when_cache_frozen) if the calling task's
    // stack is in PSRAM, as Relate's are. The dispatcher runs every
    // esp_flash_* call on its own internal-RAM task instead. It must start
    // here, on the main task, before any PSRAM-stack thread touches flash.
    let dispatcher = esp_idf_sys::flash_dispatcher::esp_flash_dispatcher_config_t {
        task_stack_size: 4096,
        task_priority: 10,
        task_core_id: i32::MAX, // tskNO_AFFINITY
        queue_size: 1,
    };
    let err = unsafe { esp_idf_sys::flash_dispatcher::esp_flash_dispatcher_init(&dispatcher) };
    log::info!("esp_flash_dispatcher_init -> {err}");

    // Make the console UART readable: without the driver, stdin on
    // ESP-IDF never blocks and reads return nothing.
    let uart = sys::CONFIG_ESP_CONSOLE_UART_NUM as sys::uart_port_t;
    let err = unsafe {
        sys::uart_driver_install(uart, 4096, 0, 0, core::ptr::null_mut(), 0)
    };
    log::info!("uart_driver_install -> {err}");
    unsafe { sys::uart_vfs_dev_use_driver(uart as i32) };

    // Run the engine on a thread with a roomy PSRAM stack. On the 64 KB
    // main task Database::open overflows the stack (it peaks near 121 KB)
    // and corrupts another task: a StoreProhibited in the FreeRTOS
    // context switch on the other core, then a reboot loop.
    let outcome = std::thread::Builder::new()
        .name("relate-tests".into())
        .stack_size(1024 * 1024)
        .spawn(run_all)
        .expect("spawn test thread")
        .join();
    if outcome.is_err() {
        log::error!("RESULT test-thread: FAIL panicked");
    }
    log_heap("done");
    log::info!("ALL TESTS FINISHED");

    // Serve the durable store over the serial console, on the same kind of
    // roomy PSRAM-stack thread the engine needs.
    let server = std::thread::Builder::new()
        .name("relate-serial".into())
        .stack_size(1024 * 1024)
        .spawn(serve_serial)
        .expect("spawn serial server thread")
        .join();
    if server.is_err() {
        log::error!("serial server thread panicked");
    }
    loop {
        std::thread::sleep(std::time::Duration::from_secs(10));
    }
}

// ------------------------------------------------------------ serial server

/// Answer one request per line on the console: `@@READY` once the store is
/// open, then one `@@<json>` line per request. The JSON is Relate's wire
/// envelope (`columns`/`rows`, or `error`) plus `elapsed_ms`.
fn serve_serial() {
    use std::io::{BufRead, Read, Write};

    let db = match relate::Database::open(STORE) {
        Ok(db) => db,
        Err(e) => {
            println!("@@{}", serde_json::json!({ "error": format!("open {STORE}: {e}") }));
            return;
        }
    };
    let mut conn = match db.connect() {
        Ok(conn) => conn,
        Err(e) => {
            println!("@@{}", serde_json::json!({ "error": format!("connect: {e}") }));
            return;
        }
    };
    // Keep the console quiet between replies: warnings and errors only.
    log::set_max_level(log::LevelFilter::Warn);
    println!("@@READY {STORE}");
    let _ = std::io::stdout().flush();

    let stdin = std::io::stdin();
    let mut raw = Vec::new();
    loop {
        raw.clear();
        let read = stdin
            .lock()
            .take(MAX_REQUEST_BYTES + 1)
            .read_until(b'\n', &mut raw);
        let reply = match read {
            Ok(0) => {
                // No input yet: the driver read returned without data.
                std::thread::sleep(std::time::Duration::from_millis(20));
                continue;
            }
            Ok(n) if n as u64 > MAX_REQUEST_BYTES => {
                // Drop the rest of the oversized line before answering.
                let mut rest = Vec::new();
                let _ = stdin.lock().read_until(b'\n', &mut rest);
                serde_json::json!({ "error": format!("request longer than {MAX_REQUEST_BYTES} bytes") })
            }
            Ok(_) => {
                // Line noise (a reset, a cable plug) is not UTF-8; decode
                // leniently so it fails as a statement, not as the reader.
                let line = String::from_utf8_lossy(&raw);
                let request = line.trim();
                if request.is_empty() {
                    continue;
                }
                answer(&mut conn, request)
            }
            Err(e) => serde_json::json!({ "error": format!("read: {e}") }),
        };
        println!("@@{reply}");
        let _ = std::io::stdout().flush();
    }
}

/// Run one request: plain Cypher, or a JSON object with `statement`, an
/// optional `parameters` object and an optional `id`, which the reply
/// echoes so a client can tell its answer from one to stray input.
fn answer(conn: &mut relate::Connection, request: &str) -> serde_json::Value {
    let mut id = None;
    let (statement, params) = if request.starts_with('{') {
        let parsed: serde_json::Value = match serde_json::from_str(request) {
            Ok(v) => v,
            Err(e) => return serde_json::json!({ "error": format!("request is not JSON: {e}") }),
        };
        id = parsed.get("id").cloned();
        let Some(statement) = parsed.get("statement").and_then(|s| s.as_str()) else {
            return serde_json::json!({ "error": "request has no \"statement\" string" });
        };
        let params = match parsed.get("parameters") {
            None | Some(serde_json::Value::Null) => None,
            Some(p @ serde_json::Value::Object(_)) => Some(p.to_string()),
            Some(_) => return serde_json::json!({ "error": "\"parameters\" must be an object" }),
        };
        (statement.to_string(), params)
    } else {
        (request.to_string(), None)
    };
    let t = std::time::Instant::now();
    let mut envelope = relate::execute_wire(conn, &statement, params.as_deref());
    if let Some(obj) = envelope.as_object_mut() {
        obj.insert(
            "elapsed_ms".into(),
            serde_json::json!(t.elapsed().as_secs_f64() * 1000.0),
        );
        if let Some(id) = id {
            obj.insert("id".into(), id);
        }
    }
    envelope
}

fn run_all() {
    report("memory-smoke", memory_smoke());

    match mount_littlefs() {
        Ok(()) => log::info!("RESULT littlefs-mount: PASS at {MOUNT}"),
        Err(e) => {
            log::error!("RESULT littlefs-mount: FAIL {e}");
            return;
        }
    }
    fs_probe();
    #[cfg(feature = "bench")]
    fs_bench();
    durable_store();

    // Least free stack this task ever had, in bytes (ESP-IDF counts bytes).
    let low = unsafe { sys::uxTaskGetStackHighWaterMark(core::ptr::null_mut()) };
    log::info!("stack high-water mark: {low} B never touched");
}

fn report<E: std::fmt::Display>(name: &str, outcome: Result<(), E>) {
    match outcome {
        Ok(()) => log::info!("RESULT {name}: PASS"),
        Err(e) => log::error!("RESULT {name}: FAIL {e}"),
    }
}

// ---------------------------------------------------------------- memory

fn memory_smoke() -> relate::Result<()> {
    let t0 = std::time::Instant::now();
    let db = relate::Database::open(":memory:")?;
    let mut conn = db.connect()?;
    log::info!("in-memory open in {:?}", t0.elapsed());

    let t = std::time::Instant::now();
    conn.query(
        "CREATE (:Person {name: 'Alice'})-[:KNOWS]->(:Person {name: 'Bob'}), \
                (:Person {name: 'Carol'})",
    )?;
    log::info!("CREATE in {:?}", t.elapsed());

    let t = std::time::Instant::now();
    let result = conn.query("MATCH (a:Person)-[:KNOWS]->(b) RETURN a.name AS a, b.name AS b")?;
    log::info!("MATCH in {:?}", t.elapsed());
    for row in &result.rows {
        log::info!("{} KNOWS {}", row[0], row[1]);
    }
    log_heap("memory-smoke");
    Ok(())
}

// --------------------------------------------------------------- LittleFS

fn mount_littlefs() -> Result<(), sys::EspError> {
    let mut conf = esp_idf_sys::littlefs::esp_vfs_littlefs_conf_t {
        base_path: c"/data".as_ptr(),
        partition_label: c"storage".as_ptr(),
        ..Default::default()
    };
    // First boot: the partition is blank, so format it.
    conf.set_format_if_mount_failed(1);
    sys::esp!(unsafe { esp_idf_sys::littlefs::esp_vfs_littlefs_register(&conf) })?;

    let (mut total, mut used) = (0usize, 0usize);
    sys::esp!(unsafe {
        esp_idf_sys::littlefs::esp_littlefs_info(c"storage".as_ptr(), &mut total, &mut used)
    })?;
    log::info!("LittleFS: {used} of {total} bytes used");
    Ok(())
}

/// What Relate's store needs from the filesystem, checked one by one.
fn fs_probe() {
    use std::fs;
    use std::io::{Read, Write};

    let dir = Path::new("/data/probe");
    let _ = fs::remove_dir_all(dir);
    if let Err(e) = fs::create_dir_all(dir) {
        log::error!("RESULT fs-mkdir: FAIL {e}");
        return;
    }
    let a = dir.join("a.txt");
    let b = dir.join("b.txt");

    // Checkpoints write a new file and rename it over the old one.
    let rename = (|| -> std::io::Result<String> {
        fs::write(&a, b"old")?;
        fs::write(&b, b"new")?;
        fs::rename(&b, &a)?;
        let mut s = String::new();
        fs::File::open(&a)?.read_to_string(&mut s)?;
        Ok(s)
    })();
    match rename {
        Ok(s) if s == "new" => log::info!("RESULT fs-rename-replace: PASS"),
        Ok(s) => log::error!("RESULT fs-rename-replace: FAIL target holds {s:?}"),
        Err(e) => log::error!("RESULT fs-rename-replace: FAIL {e}"),
    }

    // The WAL is made durable with fsync on the file.
    let file_sync = (|| -> std::io::Result<()> {
        let mut f = fs::OpenOptions::new().create(true).append(true).open(&a)?;
        f.write_all(b"+")?;
        f.sync_all()
    })();
    report("fs-file-fsync", file_sync);

    // Relate syncs a directory by opening it as a file and calling fsync.
    let dir_sync = (|| -> std::io::Result<()> { fs::File::open(dir)?.sync_all() })();
    report("fs-dir-open-fsync", dir_sync);

    // Store ownership compares file identity (device, inode).
    let identity = (|| -> std::io::Result<(u64, u64, u64, u64)> {
        use std::os::unix::fs::MetadataExt;
        fs::write(&b, b"other")?;
        let (ma, mb) = (fs::metadata(&a)?, fs::metadata(&b)?);
        Ok((ma.dev(), ma.ino(), mb.dev(), mb.ino()))
    })();
    match identity {
        Ok((da, ia, db, ib)) if (da, ia) != (db, ib) => {
            log::info!("RESULT fs-distinct-inodes: PASS a=({da},{ia}) b=({db},{ib})")
        }
        Ok((da, ia, ..)) => {
            log::error!("RESULT fs-distinct-inodes: FAIL both files report ({da},{ia})")
        }
        Err(e) => log::error!("RESULT fs-distinct-inodes: FAIL {e}"),
    }

    // Relate's file names run long; LittleFS caps names (default 64).
    let long = dir.join("a-fairly-long-file-name-like-relate-uses-0000000001.json");
    report("fs-long-name", fs::write(long, b"{}"));

    let _ = fs::remove_dir_all(dir);
}

/// Average cost of the filesystem operations a store open is made of, and
/// of raw partition reads below LittleFS. Off by default: build with
/// `--features bench`.
#[cfg(feature = "bench")]
fn fs_bench() {
    use std::fs;
    use std::io::Write;
    let dir = Path::new("/data/bench");
    let _ = fs::remove_dir_all(dir);
    if let Err(e) = fs::create_dir_all(dir) {
        log::error!("BENCH mkdir failed: {e}");
        return;
    }
    let f = dir.join("marker");
    let _ = fs::write(&f, b"0123456789");

    fn time<T>(name: &str, n: u32, mut op: impl FnMut(u32) -> std::io::Result<T>) {
        let t = std::time::Instant::now();
        let mut worst = std::time::Duration::ZERO;
        for i in 0..n {
            let one = std::time::Instant::now();
            if let Err(e) = op(i) {
                log::error!("BENCH {name}: error {e}");
                return;
            }
            worst = worst.max(one.elapsed());
        }
        log::info!("BENCH {name:<28} avg {:>9.2?}  worst {:>9.2?}  (n={n})", t.elapsed() / n, worst);
    }
    time("stat", 50, |_| fs::metadata(&f));
    time("read small file", 50, |_| fs::read(&f));
    time("open existing for write", 20, |_| fs::OpenOptions::new().write(true).open(&f));
    time("create+write, no sync", 20, |i| {
        fs::File::create(dir.join(format!("n{i}")))?.write_all(b"0123456789")
    });
    time("create+write+fsync", 20, |i| {
        let mut file = fs::File::create(dir.join(format!("s{i}")))?;
        file.write_all(b"0123456789")?;
        file.sync_all()
    });
    time("append+fsync same file", 20, |_| {
        let mut file = fs::OpenOptions::new().append(true).open(&f)?;
        file.write_all(b"x")?;
        file.sync_all()
    });
    time("rename over existing", 20, |i| {
        let tmp = dir.join("tmp");
        fs::write(&tmp, b"t")?;
        fs::rename(&tmp, dir.join(format!("s{i}")))
    });
    time("read_dir (40 entries)", 20, |_| fs::read_dir(dir).map(|d| d.count()));
    time("remove file", 20, |i| fs::remove_file(dir.join(format!("n{i}"))));
    let _ = fs::remove_dir_all(dir);

    // Raw flash reads of the storage partition, below LittleFS: what one
    // read costs through the flash dispatcher.
    let part = unsafe {
        sys::esp_partition_find_first(
            sys::esp_partition_type_t_ESP_PARTITION_TYPE_DATA,
            sys::esp_partition_subtype_t_ESP_PARTITION_SUBTYPE_ANY,
            c"storage".as_ptr(),
        )
    };
    if part.is_null() {
        log::error!("BENCH storage partition not found");
        return;
    }
    let mut buf = vec![0u8; 4096];
    for len in [16usize, 512, 4096] {
        time(&format!("partition read {len} B"), 50, |i| {
            let offset = (i as usize % 16) * 4096;
            let err = unsafe {
                sys::esp_partition_read(part, offset, buf.as_mut_ptr().cast(), len)
            };
            if err == 0 {
                Ok(())
            } else {
                Err(std::io::Error::other(format!("esp_partition_read {err}")))
            }
        });
    }
}

// ----------------------------------------------------------- durable store

/// Every file under `dir`, with its size: what a boot finds on flash.
fn list_tree(dir: &Path, out: &mut Vec<(String, u64)>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            list_tree(&path, out);
        } else {
            let len = entry.metadata().map(|m| m.len()).unwrap_or(0);
            out.push((path.display().to_string(), len));
        }
    }
}

fn log_store_files(stage: &str) {
    let mut files = Vec::new();
    list_tree(Path::new(STORE), &mut files);
    files.sort();
    let bytes: u64 = files.iter().map(|f| f.1).sum();
    log::info!("STORE [{stage}]: {} files, {bytes} B", files.len());
    for (name, len) in &files {
        log::info!("STORE   {len:>8}  {name}");
    }
}

fn durable_store() {
    log_store_files("before open");
    let t0 = std::time::Instant::now();
    let db = match relate::Database::open(STORE) {
        Ok(db) => db,
        Err(e) => {
            log::error!("RESULT store-open: FAIL {e} ({e:?})");
            return;
        }
    };
    log::info!("RESULT store-open: PASS in {:?}", t0.elapsed());

    // One :Boot node per boot: the count grows across resets if the
    // store is durable.
    let boots = (|| -> relate::Result<i64> {
        let mut conn = db.connect()?;
        let before = conn.query("MATCH (b:Boot) RETURN count(b) AS n")?;
        let n = match &before.rows[0][0] {
            relate::Value::Int(n) => *n,
            other => {
                return Err(relate::Error::internal(format!("count was {other}")));
            }
        };
        let t = std::time::Instant::now();
        conn.query(&format!("CREATE (:Boot {{n: {}}})", n + 1))?;
        log::info!("durable CREATE in {:?}", t.elapsed());
        Ok(n)
    })();
    match boots {
        Ok(n) => log::info!("RESULT store-persist: INFO {n} earlier boots recorded (this is boot {})", n + 1),
        Err(e) => log::error!("RESULT store-persist: FAIL {e}"),
    }

    // The single-writer lock: a second writable open must be refused,
    // also when the same store is spelled differently.
    let t = std::time::Instant::now();
    expect_locked("lock-second-writable-open", STORE);
    log::info!("TIMING second writable open: {:?}", t.elapsed());
    let t = std::time::Instant::now();
    expect_locked("lock-alias-path-open", "/data/./graph");
    log::info!("TIMING alias open: {:?}", t.elapsed());

    let t = std::time::Instant::now();
    match relate::Database::open_read_only(STORE) {
        Ok(_) => log::info!("RESULT lock-read-only-beside-writer: INFO admitted"),
        Err(e) => log::info!("RESULT lock-read-only-beside-writer: INFO refused: {e}"),
    }
    log::info!("TIMING read-only open+close: {:?}", t.elapsed());

    // Closing the writer releases the lock: a reopen succeeds.
    let t = std::time::Instant::now();
    drop(db);
    log::info!("TIMING writer close: {:?}", t.elapsed());
    let t = std::time::Instant::now();
    match relate::Database::open(STORE) {
        Ok(db) => {
            log::info!("TIMING reopen: {:?}", t.elapsed());
            let t = std::time::Instant::now();
            drop(db);
            log::info!("TIMING reopen close: {:?}", t.elapsed());
            log::info!("RESULT lock-released-on-close: PASS");
        }
        Err(e) => log::error!("RESULT lock-released-on-close: FAIL {e}"),
    }
    log_store_files("after this boot");
    log_heap("durable-store");
}

fn expect_locked(name: &str, path: &str) {
    match relate::Database::open(path) {
        Err(relate::Error::Locked(p)) => log::info!("RESULT {name}: PASS refused as locked ({p})"),
        Err(e) => log::error!("RESULT {name}: FAIL refused, but not as locked: {e}"),
        Ok(_) => log::error!("RESULT {name}: FAIL a second writer was admitted"),
    }
}

fn log_heap(stage: &str) {
    let internal = unsafe { sys::heap_caps_get_free_size(sys::MALLOC_CAP_INTERNAL) };
    let psram = unsafe { sys::heap_caps_get_free_size(sys::MALLOC_CAP_SPIRAM) };
    log::info!("[{stage}] free internal {internal} B, free PSRAM {psram} B");
}

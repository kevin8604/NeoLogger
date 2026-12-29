use super::tests::{push_record, push_string, sample_bag, wrapped_chunk};
use super::*;
use std::fs;
use std::io::Write;
use std::path::PathBuf;

struct Fixture {
    source: PathBuf,
    cache: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let key = NEXT_BAG_GENERATION.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!("neo-index-{}-{key}", std::process::id()));
        fs::create_dir(&base).unwrap();
        Self {
            source: base.join("test.mcap"),
            cache: base.join("test.mci"),
        }
    }

    fn reader(&self) -> McapBag {
        let file = File::open(&self.source).unwrap();
        let len = file.metadata().unwrap().len();
        McapBag::empty(Storage::File {
            reader: Mutex::new((BufReader::with_capacity(16 * 1024, file), 0)),
            len,
        })
    }

    fn open(&self) -> McapBag {
        self.reader()
            .open_cached(Some(&self.cache), &mut |_, _| true)
            .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.source);
        let _ = fs::remove_file(&self.cache);
        let _ = fs::remove_dir(self.source.parent().unwrap());
    }
}

#[test]
fn warm_index_preserves_fields_time_and_lazily_loads_payloads() {
    let files = Fixture::new();
    let bytes = sample_bag();
    let raw = &bytes[8..];
    let mut data = MAGIC.to_vec();
    push_record(
        &mut data,
        6,
        &wrapped_chunk(raw, "zstd", &zstd::bulk::compress(raw, 1).unwrap()),
    );
    fs::write(&files.source, &data).unwrap();
    let cold = files.open();
    assert_eq!(cold.health().decompressions, 1);
    let hot = files.open();
    assert_eq!(hot.health().index_status, "已复用本地索引");
    assert_eq!(hot.len(), 4);
    assert_eq!(
        hot.project("/rosout", "temp", true),
        cold.project("/rosout", "temp", true)
    );
    for i in 0..4 {
        assert_eq!(hot.log_line(i), cold.log_line(i));
        assert_eq!(hot.severity(i), cold.severity(i));
        assert_eq!(hot.timestamps(i), cold.timestamps(i));
        assert_eq!(hot.number(i, "temp"), cold.number(i, "temp"));
    }
    assert_eq!(hot.health().decompressions, 0);
    for i in 0..4 {
        assert_eq!(hot.line(i), cold.line(i));
        assert_eq!(
            hot.raw_payload(i).unwrap().data,
            cold.raw_payload(i).unwrap().data
        );
    }
    assert_eq!(hot.health().decompressions, 1);
}

#[test]
fn broken_stale_and_unwritable_cache_fall_back_without_duplicates() {
    let files = Fixture::new();
    let mut bytes = sample_bag();
    fs::write(&files.source, &bytes).unwrap();
    assert_eq!(files.open().len(), 4);
    let good = fs::read(&files.cache).unwrap();
    for offset in [0, 24, good.len() - 1] {
        let mut bad = good.clone();
        bad[offset] ^= 1;
        fs::write(&files.cache, &bad).unwrap();
        let rebuilt = files.open();
        assert_eq!(rebuilt.len(), 4);
        assert_eq!(rebuilt.health().index_status, "已新建本地索引");
    }
    fs::write(&files.cache, &good[..good.len() - 3]).unwrap();
    assert_eq!(files.open().len(), 4);
    let mtime = files.source.metadata().unwrap().modified().unwrap();
    let pos = bytes.windows(5).position(|s| s == b"ERROR").unwrap();
    bytes[pos..pos + 5].copy_from_slice(b"FATAL");
    fs::write(&files.source, &bytes).unwrap();
    File::options()
        .write(true)
        .open(&files.source)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    assert_eq!(files.open().severity(0), crate::Severity::Fatal);
    let previous = fs::read(&files.cache).unwrap();
    bytes.push(5);
    fs::write(&files.source, &bytes).unwrap();
    let partial = files.open();
    assert!(!partial.health().complete);
    assert_eq!(previous, fs::read(&files.cache).unwrap());
    drop(partial);
    bytes.pop();
    bytes.extend_from_slice(&sample_bag()[8..]);
    fs::write(&files.source, &bytes).unwrap();
    assert_eq!(files.open().len(), 8);
    let blocked = files
        .reader()
        .open_cached(Some(&files.cache.join("bad")), &mut |_, _| true)
        .unwrap();
    assert_eq!(blocked.len(), 8);
    assert!(blocked.health().index_status.contains("未写入"));
}

#[test]
fn cancelling_index_creation_and_restore_never_publishes_a_partial_cache() {
    let files = Fixture::new();
    fs::write(&files.source, sample_bag()).unwrap();
    let result = files
        .reader()
        .open_cached(Some(&files.cache), &mut |at, size| at != size);
    assert_eq!(result.err().unwrap().kind(), io::ErrorKind::Interrupted);
    assert!(!files.cache.exists());
    assert_eq!(
        fs::read_dir(files.source.parent().unwrap())
            .unwrap()
            .count(),
        1
    );
    assert_eq!(files.open().len(), 4);
    let result = files
        .reader()
        .open_cached(Some(&files.cache), &mut |_, size| size != 4);
    assert_eq!(result.err().unwrap().kind(), io::ErrorKind::Interrupted);
    assert_eq!(files.open().health().index_status, "已复用本地索引");
}

// Build an MCAP with repeated compressed chunks, non-monotonic timestamps,
// Message Index, summary, statistics and a checksummed footer.
fn indexed_file(
    files: &Fixture,
    blocks: u64,
    payload: &[u8],
    encoding: &str,
    bad_offset: bool,
    bad_count: bool,
) {
    let mut file = File::create(&files.source).unwrap();
    let mut head = MAGIC.to_vec();
    push_record(&mut head, 1, &[0; 8]);
    let mut channel = vec![1, 0, 0, 0];
    push_string(&mut channel, "/binary");
    push_string(&mut channel, encoding);
    channel.extend(0u32.to_le_bytes());
    push_record(&mut head, 4, &channel);
    file.write_all(&head).unwrap();
    let mut summary = Vec::new();
    push_record(&mut summary, 4, &channel);
    let mut raw = Vec::new();
    let mut index = vec![1, 0];
    index.extend(32u32.to_le_bytes());
    for ns in [20u64, 10] {
        let mut msg = vec![1, 0, 0, 0, 0, 0];
        msg.extend(ns.to_le_bytes());
        msg.extend((ns - 2).to_le_bytes());
        msg.extend(payload);
        index.extend(ns.to_le_bytes());
        index.extend(
            if bad_offset {
                u64::MAX
            } else {
                raw.len() as u64
            }
            .to_le_bytes(),
        );
        push_record(&mut raw, 5, &msg);
    }
    let encoded = zstd::bulk::compress(&raw, 1).unwrap();
    let mut chunk = wrapped_chunk(&raw, "zstd", &encoded);
    chunk[..8].copy_from_slice(&10u64.to_le_bytes());
    chunk[8..16].copy_from_slice(&20u64.to_le_bytes());
    let mut block = Vec::new();
    push_record(&mut block, 6, &chunk);
    let length = block.len() as u64;
    push_record(&mut block, 7, &index);
    for _ in 0..blocks {
        let at = file.stream_position().unwrap();
        file.write_all(&block).unwrap();
        let mut hint = chunk[..16].to_vec();
        hint.extend(at.to_le_bytes());
        hint.extend(length.to_le_bytes());
        hint.extend(10u32.to_le_bytes());
        hint.extend(1u16.to_le_bytes());
        hint.extend((at + length).to_le_bytes());
        hint.extend((block.len() as u64 - length).to_le_bytes());
        push_string(&mut hint, "zstd");
        hint.extend((encoded.len() as u64).to_le_bytes());
        hint.extend((raw.len() as u64).to_le_bytes());
        push_record(&mut summary, 8, &hint);
    }
    let mut end = Vec::new();
    push_record(&mut end, 15, &[0; 4]);
    file.write_all(&end).unwrap();
    let start = file.stream_position().unwrap();
    let mut stats = (blocks * 2 + u64::from(bad_count)).to_le_bytes().to_vec();
    stats.extend(0u16.to_le_bytes());
    stats.extend(1u32.to_le_bytes());
    stats.extend([0; 8]);
    stats.extend((blocks as u32).to_le_bytes());
    stats.extend(&chunk[..16]);
    stats.extend(0u32.to_le_bytes());
    push_record(&mut summary, 11, &stats);
    summary.push(2);
    summary.extend(20u64.to_le_bytes());
    summary.extend(start.to_le_bytes());
    summary.extend(0u64.to_le_bytes());
    summary.extend(crc32fast::hash(&summary).to_le_bytes());
    summary.extend(MAGIC);
    file.write_all(&summary).unwrap();
}

#[test]
fn native_index_defers_until_publish_clock_or_payload_and_reuses_chunk() {
    let files = Fixture::new();
    indexed_file(&files, 2, &[0, 1, 2, 3], "cdr", false, false);
    let reference = decode(&fs::read(&files.source).unwrap()).bag;
    for _ in 0..2 {
        let bag = files.open();
        assert_eq!(bag.health().deferred_chunks, 2);
        assert_eq!(bag.len(), 4);
        assert_eq!(bag.clock_time(0, crate::McapClock::LogTime), 20);
        assert_eq!(bag.clock_time(1, crate::McapClock::HeaderStamp), 10);
        assert_eq!(bag.health().decompressions, 0);
        assert_eq!(bag.timestamps(0), (20, 18, 0));
        assert_eq!(bag.raw_payload(1).unwrap().data, [0, 1, 2, 3]);
        assert_eq!(bag.health().decompressions, 1);
        for i in 0..4 {
            assert_eq!(bag.log_line(i), reference.log_line(i));
            assert_eq!(bag.line(i), reference.line(i));
        }
        assert_eq!(bag.health().decompressions, 2);
    }
}

#[test]
fn structured_channels_and_bad_native_hints_take_the_full_path() {
    let files = Fixture::new();
    for (encoding, offset, count) in [
        ("json", false, false),
        ("cdr", true, false),
        ("cdr", false, true),
    ] {
        indexed_file(
            &files,
            2,
            br#"{"level":"ERROR","temp":42}"#,
            encoding,
            offset,
            count,
        );
        let bag = files.open();
        assert_eq!(bag.len(), 4);
        assert_eq!(bag.health().deferred_chunks, 0);
        assert_eq!(bag.health().decompressions, 2);
        assert_eq!(bag.number(0, "temp"), Some(42.0));
        assert_eq!(bag.severity(3), crate::Severity::Error);
    }
}

#[test]
fn damaged_summary_does_not_replace_data_section_channels() {
    let files = Fixture::new();
    indexed_file(&files, 2, &[1; 10], "cdr", false, false);
    let mut data = fs::read(&files.source).unwrap();
    let topic = data.windows(7).rposition(|v| v == b"/binary").unwrap();
    data[topic..topic + 7].copy_from_slice(b"/broken");
    fs::write(&files.source, data).unwrap();
    let bag = files.open();
    assert_eq!(bag.health().deferred_chunks, 0);
    assert_eq!(bag.len(), 4);
    assert_eq!(bag.topic(0), "/binary");
    assert_eq!(bag.raw_payload(0).unwrap().name, "/binary");
}

#[test]
fn deferred_chunk_crc_error_is_reported_in_health() {
    let files = Fixture::new();
    indexed_file(&files, 1, &[0; 16], "cdr", false, false);
    let mut data = fs::read(&files.source).unwrap();
    let mut body = &data[8..];
    while body[0] != 6 {
        body = &body[1..];
        take_bytes_u64(&mut body).unwrap();
    }
    let crc = data.len() - body.len() + 9 + 24;
    data[crc] ^= 1;
    fs::write(&files.source, data).unwrap();
    let bag = files.open();
    assert_eq!(bag.health().deferred_chunks, 1);
    assert!(bag.raw_payload(0).unwrap_err().contains("CRC"));
    assert!(!bag.health().complete);
    assert!(bag.health().error.unwrap().contains("CRC"));
}

#[test]
#[ignore = "writes a temporary 1 GiB MCAP; run explicitly with --ignored --nocapture"]
fn gigabyte_index_benchmark() {
    use std::time::Instant;
    let files = Fixture::new();
    let mut payload = vec![0u8; 128 * 1024];
    let mut seed = 7u64;
    for bytes in payload.as_chunks_mut::<8>().0 {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        bytes.copy_from_slice(&seed.to_le_bytes());
    }
    indexed_file(&files, 8192, &payload, "cdr", false, false);
    println!("MCAP {} bytes", files.source.metadata().unwrap().len());
    for _ in 0..2 {
        let t = Instant::now();
        let bag = files.open();
        let elapsed = t.elapsed();
        assert_eq!(bag.len(), 16384);
        assert_eq!(bag.health().decompressions, 0);
        println!(
            "{} {elapsed:?}, cache {} bytes",
            bag.health().index_status,
            files.cache.metadata().unwrap().len()
        );
        assert_eq!(bag.raw_payload(16383).unwrap().data, payload);
        assert_eq!(bag.health().decompressions, 1);
    }
    let mut full = files.reader();
    let t = Instant::now();
    full.parse_from(8, &mut |_, _| true, None).unwrap();
    full.finish_stats();
    println!(
        "full scan {:?}, {} chunks",
        t.elapsed(),
        full.health().decompressions
    );
    assert_eq!(full.len(), 16384);
}

#[test]
fn ros2_warm_index_preserves_schema_and_delays_decompression() {
    for (encoding, source, tag) in [
        ("ros2msg", "uint32 rpm", 1),
        (
            "ros2idl",
            "module demo { module msg { struct Status { unsigned long rpm; }; }; };",
            7,
        ),
        (
            "ros2idl",
            "module demo { module msg { @appendable struct Status { uint32 rpm; }; }; };",
            9,
        ),
    ] {
        check_ros_index(encoding, source, tag);
    }
}
fn check_ros_index(encoding: &str, source: &str, tag: u8) {
    let files = Fixture::new();
    let mut raw = vec![];
    let mut schema = 1u16.to_le_bytes().to_vec();
    for item in ["demo/msg/Status", encoding, source] {
        push_string(&mut schema, item);
    }
    push_record(&mut raw, 3, &schema);
    let mut channel = vec![1, 0, 1, 0];
    push_string(&mut channel, "/motor");
    push_string(&mut channel, "cdr");
    channel.extend(0u32.to_le_bytes());
    push_record(&mut raw, 4, &channel);
    let mut msg = vec![0; 22];
    msg[0] = 1;
    msg.extend([0, tag, 0, 0]);
    if tag == 9 {
        msg.extend(4u32.to_le_bytes());
    }
    msg.extend(800u32.to_le_bytes());
    push_record(&mut raw, 5, &msg);
    let mut data = MAGIC.to_vec();
    push_record(
        &mut data,
        6,
        &wrapped_chunk(&raw, "zstd", &zstd::bulk::compress(&raw, 1).unwrap()),
    );
    fs::write(&files.source, data).unwrap();
    assert_eq!(files.open().attributes(0).unwrap()["rpm"], 800);
    let b = files.open();
    assert_eq!(b.health().index_status, "已复用本地索引");
    assert_eq!(b.ros_channels().next().unwrap().embedded, Some(source));
    assert_eq!(b.health().decompressions, 0);
    assert_eq!(b.attributes(0).unwrap()["rpm"], 800);
    let mut defs = ros2::Definitions::default();
    defs.types
        .insert("demo/msg/Status".into(), "uint32 speed".into());
    assert_eq!(b.preview_ros(0, &defs).unwrap()["speed"], 800);
    assert_eq!(b.attributes(0).unwrap()["rpm"], 800);
    b.set_ros_definitions(Arc::new(defs));
    assert_eq!(b.attributes(0).unwrap()["speed"], 800);
    b.set_ros_definitions(Arc::default());
    assert_eq!(b.attributes(0).unwrap()["rpm"], 800);
    assert_eq!(b.health().decompressions, 1);
}

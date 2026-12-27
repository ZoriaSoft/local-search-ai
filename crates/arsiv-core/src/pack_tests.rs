//! Index packs: a folder read on one computer is added on another from the
//! pack, without reading its unchanged files again.

use super::tests::{request, test_engine, write_docx};
use super::*;
use crate::pack::{PACK_FILE_NAME, PACK_FORMAT};

fn barrier(engine: &Engine) {
    let (tx, rx) = channel();
    engine.jobs.send(Job::Barrier(tx)).unwrap();
    rx.recv_timeout(Duration::from_secs(60)).expect("indexer did not finish its queued work");
}

fn code(error: anyhow::Error) -> Option<&'static str> {
    error.downcast_ref::<EngineError>().map(EngineError::code)
}

/// Copies a tree keeping every file's modification time, as a second
/// computer sees the same files on a share.
fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
            let modified = entry.metadata().unwrap().modified().unwrap();
            std::fs::File::options().write(true).open(&target).unwrap().set_modified(modified).unwrap();
        }
    }
}

fn indexed_at(engine: &Engine, path: &Path) -> Option<i64> {
    engine
        .catalog
        .lock()
        .db_for_tests()
        .query_row("SELECT indexed_at FROM files WHERE path=?1", [path_key(path)], |r| r.get(0))
        .ok()
}

fn source_folder() -> (tempfile::TempDir, PathBuf, Arc<Engine>, i64) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("pc1").join("Ortak Arşiv");
    std::fs::create_dir_all(root.join("alt klasör")).unwrap();
    write_docx(&root.join("sözleşme.docx"), "kira sozlesmesi paylasimpaketi");
    std::fs::write(root.join("alt klasör").join("not.txt"), "kira notu paylasimpaketi").unwrap();
    std::fs::write(root.join("bozuk.docx"), b"not a docx").unwrap();
    std::fs::write(root.join("sunucu.log"), "log satiri paylasimpaketi").unwrap();
    let engine = test_engine(&dir.path().join("data1"));
    let folder = engine.index_folder_blocking(root.to_str().unwrap(), &|_| {}).unwrap();
    (dir, root, engine, folder)
}

#[test]
fn a_pack_moves_a_folder_to_another_computer_without_reading_it_again() {
    let (dir, root, first, folder) = source_folder();
    assert_eq!(first.search(&request("paylasimpaketi", 20, 0)).unwrap().total, 2);
    let pack = dir.path().join("paylasim").join("arsiv.zarsiv");
    std::fs::create_dir_all(pack.parent().unwrap()).unwrap();
    let info = first.export_folder_pack(folder, &pack, "9.9.9").unwrap();
    assert_eq!(info.file_count, 2, "the two readable files (log is not a selected kind)");
    assert_eq!(info.app_version, "9.9.9");
    assert_eq!(info.source_folder, first.folders().unwrap()[0].path);
    // The pack says when the folder was read and which period it covers.
    assert_eq!(info.last_scan_at, first.folders().unwrap()[0].last_scan);
    assert!(info.last_scan_at.is_some());
    let (oldest, newest) = (info.oldest_modified.unwrap(), info.newest_modified.unwrap());
    assert!(oldest <= newest && newest <= info.created_at);
    assert_eq!(info.failure_count, 1, "the broken docx");
    // Nothing half-written is left beside the pack.
    let beside: Vec<_> = std::fs::read_dir(pack.parent().unwrap()).unwrap().collect();
    assert_eq!(beside.len(), 1);

    // The second computer reaches the same files under another path.
    let other = dir.path().join("pc2").join("Z").join("Arşiv kopyası");
    copy_tree(&root, &other);
    let second = test_engine(&dir.path().join("data2"));
    let added = second.add_folder_from_pack(other.to_str().unwrap(), None, &pack).unwrap();
    barrier(&second);
    assert_eq!(second.search(&request("paylasimpaketi", 20, 0)).unwrap().total, 2);
    let hits = second.search(&request("sozlesmesi", 20, 0)).unwrap();
    assert!(hits.hits.iter().all(|hit| Path::new(&hit.path).starts_with(&other)), "paths are re-rooted");

    // Unchanged files kept the first computer's read (not read again).
    let docx = Path::new(&added.path).join("sözleşme.docx");
    let docx_first = Path::new(&first.folders().unwrap()[0].path).join("sözleşme.docx");
    assert!(indexed_at(&second, &docx).is_some());
    assert_eq!(indexed_at(&second, &docx), indexed_at(&first, &docx_first));
    let failures = second.failures(None).unwrap();
    assert_eq!(failures.len(), 1, "the known unreadable file came along: {failures:?}");
    assert!(Path::new(&failures[0].path).starts_with(&added.path));
    assert!(!second.catalog.lock().index_dirty().unwrap());
    let info = second.folders().unwrap().into_iter().find(|f| f.id == added.id).unwrap();
    assert_eq!(info.indexed_count, 2);
    assert!(info.last_scan.is_some());

    // A file changed after the pack was made is read again by the scan.
    std::fs::write(Path::new(&added.path).join("alt klasör").join("not.txt"), "yeni icerik degisikligi burada").unwrap();
    second.reindex(Some(added.id)).unwrap();
    barrier(&second);
    assert_eq!(second.search(&request("degisikligi", 20, 0)).unwrap().total, 1);
    assert_eq!(second.search(&request("paylasimpaketi", 20, 0)).unwrap().total, 1);
}

#[test]
fn a_pack_saved_in_its_folder_is_found_and_never_indexed() {
    let (_dir, root, engine, folder) = source_folder();
    let before = engine.document_count().unwrap();
    assert!(engine.find_folder_pack(&root).is_none());
    engine.export_folder_pack(folder, &root.join(PACK_FILE_NAME), "1.0.0").unwrap();
    let found = engine.find_folder_pack(&root).expect("pack beside the files");
    assert_eq!(found.file_count, 2);
    engine.reindex(Some(folder)).unwrap();
    barrier(&engine);
    assert_eq!(engine.document_count().unwrap(), before);
}

#[test]
fn kinds_not_selected_on_import_are_left_out() {
    let (dir, root, first, folder) = source_folder();
    let pack = dir.path().join("arsiv.zarsiv");
    first.export_folder_pack(folder, &pack, "1.0.0").unwrap();
    let other = dir.path().join("pc2");
    copy_tree(&root, &other);
    let second = test_engine(&dir.path().join("data2"));
    let added = second.add_folder_from_pack(other.to_str().unwrap(), Some(&[FileKind::Text][..]), &pack).unwrap();
    barrier(&second);
    assert_eq!(added.kinds, vec![FileKind::Text]);
    assert_eq!(second.document_count().unwrap(), 1);
    assert!(second.failures(None).unwrap().is_empty(), "a .docx failure is not a selected kind");
}

#[test]
fn foreign_vectors_are_dropped_and_matching_ones_kept() {
    let dir = tempfile::tempdir().unwrap();
    let mut source = Catalog::open(&dir.path().join("a.db")).unwrap();
    let root = dir.path().join("kaynak");
    let folder = source.add_folder(root.to_str().unwrap()).unwrap();
    let root_key = source.folder_path(folder).unwrap().unwrap();
    let path = root.join("a.txt");
    let record = FileRecord {
        path: path_key(&path), folder_id: folder, kind: FileKind::Text, size: 5, modified: 100,
        modified_subsec: Some(7), page_count: 1, ocr_pages: 0, low_confidence_pages: 0, failed_pages: 0,
        content_hash: Some("h".into()), ocr_language: None,
    };
    let page = crate::model::PageText::new(0, "metin".into(), TextSource::Native, None);
    source.store(&record, &[page], &[(0, vec![0.5; 4])], None, true, 1).unwrap();
    drop(source);
    let pack = dir.path().join("p.zarsiv");
    let meta = crate::pack::PackMeta { app_version: "1", ocr_language: "tur", vector_id: "x", extract_version: 2 };
    crate::pack::write_pack(&dir.path().join("a.db"), &dir.path().join("scratch"), folder, &root_key, &FileKind::DEFAULT, &meta, &pack).unwrap();

    for keep in [false, true] {
        let mut target = Catalog::open(&dir.path().join(format!("b{keep}.db"))).unwrap();
        let other = dir.path().join("hedef");
        let id = target.add_folder(other.to_str().unwrap()).unwrap();
        assert_eq!(target.import_pack(id, &pack, &FileKind::DEFAULT, keep).unwrap(), 1);
        let key = path_key(&other.join("a.txt"));
        let record = target.file(&key).unwrap().expect("re-rooted record");
        assert_eq!((record.size, record.modified, record.modified_subsec), (5, 100, Some(7)));
        assert_eq!(target.pages(&key).unwrap()[0].text, "metin");
        assert_eq!(target.chunks(&key).unwrap().len(), keep as usize);
        assert_eq!(target.unembedded_count().unwrap(), (!keep) as usize);
        assert!(target.index_dirty().unwrap(), "the search index must be rebuilt");
    }
}

#[test]
fn packs_from_newer_builds_and_other_files_are_refused() {
    let (dir, _root, engine, folder) = source_folder();
    let pack = dir.path().join("arsiv.zarsiv");
    engine.export_folder_pack(folder, &pack, "1.0.0").unwrap();
    rusqlite::Connection::open(&pack)
        .unwrap()
        .execute("UPDATE meta SET value=?1 WHERE key='format'", [(PACK_FORMAT + 1).to_string()])
        .unwrap();
    assert_eq!(code(engine.pack_info(&pack).unwrap_err()), Some("pack_unsupported"));
    let junk = dir.path().join("junk.zarsiv");
    std::fs::write(&junk, b"not a pack at all").unwrap();
    assert_eq!(code(engine.pack_info(&junk).unwrap_err()), Some("pack_invalid"));
    // A refused pack adds no folder.
    let other = dir.path().join("pc2");
    std::fs::create_dir_all(&other).unwrap();
    assert_eq!(code(engine.add_folder_from_pack(other.to_str().unwrap(), None, &junk).unwrap_err()), Some("pack_invalid"));
    assert_eq!(engine.folders().unwrap().len(), 1);
}

/// The second computer reaches the share by its UNC name (`\\\\server\\share`)
/// while the first used a local path. Windows only; skipped when the admin
/// share is not reachable.
#[cfg(windows)]
#[test]
fn a_pack_works_across_a_unc_path() {
    let (dir, root, first, folder) = source_folder();
    let pack = dir.path().join("arsiv.zarsiv");
    first.export_folder_pack(folder, &pack, "1.0.0").unwrap();
    let other = dir.path().join("pc2").join("Paylaşım");
    copy_tree(&root, &other);
    let local = crate::catalog::display_path(&std::fs::canonicalize(&other).unwrap());
    let Some((drive, rest)) = local.split_once(":\\") else { return };
    let unc = format!("\\\\localhost\\{drive}$\\{rest}");
    if !Path::new(&unc).is_dir() {
        eprintln!("skipped: {unc} not reachable");
        return;
    }
    let second = test_engine(&dir.path().join("data2"));
    let added = second.add_folder_from_pack(&unc, None, &pack).unwrap();
    barrier(&second);
    assert!(added.path.starts_with("\\\\"), "{}", added.path);
    assert_eq!(second.search(&request("paylasimpaketi", 20, 0)).unwrap().total, 2);
    let docx = Path::new(&added.path).join("sözleşme.docx");
    let docx_first = Path::new(&first.folders().unwrap()[0].path).join("sözleşme.docx");
    assert_eq!(indexed_at(&second, &docx), indexed_at(&first, &docx_first), "not read again over the share");
}

#[test]
fn pack_preserves_doc_meta_and_ocr_word_boxes_without_reading_source_files() {
    let dir = tempfile::tempdir().unwrap();
    let mut source = Catalog::open(&dir.path().join("a.db")).unwrap();
    let root = dir.path().join("kaynak");
    std::fs::create_dir_all(&root).unwrap();
    let folder = source.add_folder(root.to_str().unwrap()).unwrap();
    let root_key = source.folder_path(folder).unwrap().unwrap();
    let path = root.join("tarama.pdf");
    let record = FileRecord {
        path: path_key(&path), folder_id: folder, kind: FileKind::Pdf, size: 120, modified: 200,
        modified_subsec: Some(9), page_count: 1, ocr_pages: 1, low_confidence_pages: 0, failed_pages: 0,
        content_hash: Some("hh".into()), ocr_language: Some("tur".into()),
    };
    let word = crate::model::WordBox { text: "Sözleşme".into(), x: 0.1, y: 0.2, w: 0.25, h: 0.03 };
    let page = crate::model::PageText::new(0, "Sözleşme metni".into(), TextSource::Ocr, Some(0.92)).with_words(vec![word.clone()]);
    source.store(&record, &[page], &[], None, true, 10).unwrap();
    source.set_meta(&record.path, &DocMeta { author: Some("Ahmet Yılmaz".into()), title: Some("Kira Belgesi".into()) }).unwrap();
    drop(source);

    let pack = dir.path().join("meta-words.zarsiv");
    let meta = crate::pack::PackMeta { app_version: "0.6.1", ocr_language: "tur", vector_id: "x", extract_version: 2 };
    crate::pack::write_pack(&dir.path().join("a.db"), &dir.path().join("scratch"), folder, &root_key, &FileKind::DEFAULT, &meta, &pack).unwrap();

    // Target folder has NO files on disk at all — metadata and OCR word boxes must come purely from the pack.
    let mut target = Catalog::open(&dir.path().join("b.db")).unwrap();
    let other = dir.path().join("hedef");
    std::fs::create_dir_all(&other).unwrap();
    let id = target.add_folder(other.to_str().unwrap()).unwrap();
    assert_eq!(target.import_pack(id, &pack, &FileKind::DEFAULT, true).unwrap(), 1);
    let key = path_key(&other.join("tarama.pdf"));
    let imported_meta = target.meta(&key).unwrap().expect("meta_read=1 preserved");
    assert_eq!(imported_meta.author.as_deref(), Some("Ahmet Yılmaz"));
    assert_eq!(imported_meta.title.as_deref(), Some("Kira Belgesi"));
    let boxes = target.page_words(&key, 0).unwrap().expect("OCR word boxes preserved");
    assert_eq!(boxes.len(), 1);
    assert_eq!(boxes[0].text, word.text);
    assert!((boxes[0].x - word.x).abs() < 1e-4);
}

#[test]
fn intranet_publisher_delta_and_subscriber_sync_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let share = dir.path().join("ortak-paylasim");
    std::fs::create_dir_all(&share).unwrap();
    std::fs::write(share.join("ilk.txt"), "birinci belge kurumsal arsiv").unwrap();
    std::fs::write(share.join("silinecek.txt"), "silinecek eski dosya benzersizkelime").unwrap();

    // Machine 1: Publisher scans and publishes revision 1 (base pack).
    let pub_engine = test_engine(&dir.path().join("pub-data"));
    let pub_folder = pub_engine.index_folder_blocking(share.to_str().unwrap(), &|_| {}).unwrap();
    pub_engine.set_folder_sync(pub_folder, crate::sync::FolderSyncMode::Publisher, false).unwrap();
    barrier(&pub_engine);
    let r1 = pub_engine.publish_folder_sync(pub_folder, "0.7.0").unwrap();
    assert_eq!(r1.revision, 1);
    let manifest = pub_engine.find_shared_manifest(&share).unwrap().expect("manifest.json created");
    assert_eq!(manifest.revision, 1);
    assert_eq!(manifest.file_count, 2);

    // Re-indexing publisher must NEVER index `.zoria-index/*`.
    pub_engine.reindex(Some(pub_folder)).unwrap();
    barrier(&pub_engine);
    assert_eq!(pub_engine.document_count().unwrap(), 2);

    // Machine 2: Subscriber joins the same share without scanning/OCR'ing.
    let sub_engine = test_engine(&dir.path().join("sub-data"));
    let sub_folder = sub_engine.add_folder_subscriber(share.to_str().unwrap(), None, false).unwrap();
    barrier(&sub_engine);
    assert_eq!(sub_folder.sync_mode, crate::sync::FolderSyncMode::Subscriber);
    assert_eq!(sub_engine.search(&request("kurumsal", 10, 0)).unwrap().total, 1);
    assert_eq!(sub_engine.search(&request("benzersizkelime", 10, 0)).unwrap().total, 1);

    // Machine 1 adds a new file, updates one, deletes one -> publishes compact delta revision 2.
    std::fs::write(share.join("yeni.txt"), "ikinci dalga delta icerigi").unwrap();
    std::fs::remove_file(share.join("silinecek.txt")).unwrap();
    pub_engine.reindex(Some(pub_folder)).unwrap();
    barrier(&pub_engine);
    let manifest2 = pub_engine.find_shared_manifest(&share).unwrap().expect("updated manifest");
    assert!(manifest2.revision >= 2, "auto-publish produced delta revision: {:?}", manifest2);
    assert!(!manifest2.deltas.is_empty(), "delta pack created");

    // Machine 2 pulls ONLY the delta incrementally (no full rebuild).
    let sync = sub_engine.sync_folder(sub_folder.id).unwrap();
    assert!(!sync.up_to_date);
    assert!(!sync.compacted, "incremental delta path");
    assert_eq!(sync.revision, manifest2.revision);
    assert_eq!(sub_engine.search(&request("delta", 10, 0)).unwrap().total, 1);
    assert_eq!(sub_engine.search(&request("benzersizkelime", 10, 0)).unwrap().total, 0);

    // Second sync when nothing changed is an instant no-op.
    let noop = sub_engine.sync_folder(sub_folder.id).unwrap();
    assert!(noop.up_to_date);
}

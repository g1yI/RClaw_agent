use super::*;
use crate::{BrainEngine, SqliteEngine};

struct Brain {
    engine: SqliteEngine,
    store: Arc<Store>,
    _dir: tempfile::TempDir,
}
impl Brain {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("brain.db");
        let mut engine = SqliteEngine::with_config(&path, Config::default());
        engine.connect().unwrap();
        engine.init_schema().unwrap();
        let store = Arc::new(Store::new(&path, dir.path(), &Config::default()));
        Self {
            engine,
            store,
            _dir: dir,
        }
    }
    fn conn(&self) -> &Connection {
        self.engine.connection().unwrap()
    }
    fn snapshot(&self) -> Snapshot {
        self.store
            .snapshot(
                &[
                    "pages",
                    "documents",
                    "parsed",
                    "ocr",
                    "vectors",
                    "deletions",
                    "research",
                    "media",
                ]
                .map(str::to_string),
                &["*".into()],
            )
            .unwrap()
    }
    fn receive(&self, source: Snapshot) {
        let input = source
            .items
            .into_iter()
            .map(|(key, item)| Change {
                key,
                item: Some(item),
                conflict: false,
            })
            .collect();
        let result = self.snapshot().apply(input).unwrap();
        assert!(result.deferred.is_empty(), "{:?}", result.deferred);
    }
    fn seed(&self) {
        self.conn()
            .execute_batch(
                "
        INSERT INTO pages(id,slug,title,compiled_truth,compiled_truth_tokens) VALUES(71,'notes/sync','review','verified','verified');
        INSERT INTO tags(page_id,tag) VALUES(71,'blue');
        INSERT INTO raw_data(page_id,source,data) VALUES(71,'source','{}');
        INSERT INTO timeline(page_id,date,summary) VALUES(71,'2025-07-12','event');
        INSERT INTO links(from_slug,to_slug) VALUES('notes/sync','notes/other');
        INSERT INTO chunks(id,page_id,chunk_text) VALUES(85,71,'verified');
        INSERT INTO code_edges(from_slug,from_symbol,to_slug,to_symbol,edge_type,from_chunk_id) VALUES('notes/sync','a','notes/other','b','call',85);
        INSERT INTO code_edges_symbol(from_chunk_id,from_symbol_qualified,to_symbol_qualified,edge_type) VALUES(85,'a','b','call');
        INSERT INTO page_versions(id,page_id,compiled_truth,title) VALUES(37,71,'before','original');
        INSERT INTO kb_libraries(id,name) VALUES(42,'library');
        INSERT INTO kb_folders(id,library_id,name) VALUES(43,42,'folder');
        INSERT INTO kb_documents(id,library_id,folder_id,original_name,content_hash,extension,mime_type,original_path,current_version_id,ocr_status,summary)
          VALUES(44,42,43,'paper.pdf','doc-hash','pdf','application/pdf','local-private-path',45,'ready','summary');
        INSERT INTO kb_document_versions(id,document_id,index_status) VALUES(45,44,'ready');
        INSERT INTO kb_document_sections(id,document_id,title) VALUES(46,44,'intro');
        INSERT INTO kb_document_nodes(id,library_id,document_id,version_id,section_id,content,content_tokens) VALUES(47,42,44,45,46,'portable','portable');
        INSERT INTO kb_media_assets(library_id,document_id,version_id,node_id,media_type,storage_path,caption) VALUES(42,44,45,47,'image','local-private-path','diagram');
        INSERT INTO kb_passage_spans(library_id,document_id,node_id,content) VALUES(42,44,47,'snippet');
        INSERT INTO kb_tables(id,document_id,version_id) VALUES(48,44,45);
        INSERT INTO kb_table_rows(table_id,row_text) VALUES(48,'row');
        INSERT INTO kb_document_summaries(document_id,section_id,summary_text) VALUES(44,46,'brief');
        INSERT INTO kb_document_ocr_pages(document_id,page_number,text) VALUES(44,3,'recognized');
        INSERT INTO kb_document_ocr_blocks(document_id,page_number,content) VALUES(44,3,'block');
        INSERT INTO source_artifacts(id,artifact_uid,sha256,original_name) VALUES(49,'file-a','doc-hash','paper.pdf');
        INSERT INTO artifact_occurrences(id,occurrence_uid,artifact_id,library_id,folder_id) VALUES(50,'occ-a',49,42,43);
        INSERT INTO artifact_projections(artifact_id,occurrence_id,projection_type,projection_key,projection_ref) VALUES(49,50,'kb_document','library:42','kb_document:44');
        INSERT INTO promotion_candidates(id,artifact_id,occurrence_id,kb_document_id,kb_node_id,candidate_type,target_slug,status,review_notes)
            VALUES(51,49,50,44,47,'page_update','notes/sync','applied','snapshot_version_id:37');
        INSERT INTO artifact_projections(artifact_id,occurrence_id,projection_type,projection_ref,status,metadata_json)
            VALUES(49,50,'brain_page_update','brain_page:notes/sync','active','{\"candidate_id\":51,\"path\":\"local-private-path\"}');
        UPDATE promotion_candidates SET evidence_json='{\"kb_document_id\":44,\"kb_node_id\":47}',candidate_fingerprint='local';
        INSERT INTO provenance_ledger(artifact_id,occurrence_id,kb_document_id,kb_node_id,promotion_candidate_id,brain_slug,quote_text)
            VALUES(49,50,44,47,51,'notes/sync','quote');
        INSERT INTO artifact_events(artifact_id,occurrence_id,event_type) VALUES(49,50,'reviewed');
        INSERT INTO kb_sources(id,library_id,display_name) VALUES(52,42,'source');
        INSERT INTO kb_source_items(source_id,document_id,content_hash) VALUES(52,44,'doc-hash');",
            )
            .unwrap();
    }
}

#[test]
fn portable_graph_rebuilds_fts_and_rolls_back_against_local_ids() {
    let (a, b) = (Brain::new(), Brain::new());
    a.seed();
    let snapshot = a.snapshot();
    assert!(!serde_json::to_string(&snapshot.items)
        .unwrap()
        .contains("local-private-path"));
    b.receive(snapshot);
    let count = |sql: &str| b.conn().query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
    assert_eq!(count("SELECT COUNT(*) FROM pragma_foreign_key_check"), 0);
    assert_eq!(
        count("SELECT COUNT(*) FROM kb_doc_fts WHERE kb_doc_fts MATCH 'portable'"),
        1
    );
    assert_eq!(
        count("SELECT COUNT(*) FROM pages_fts WHERE pages_fts MATCH 'verified'"),
        1
    );
    assert_eq!(
        count(
            "SELECT COUNT(*) FROM kb_documents d JOIN kb_folders f ON f.id=d.folder_id JOIN kb_document_versions v ON v.id=d.current_version_id
        JOIN kb_document_nodes n ON n.version_id=v.id JOIN kb_document_ocr_pages o ON o.document_id=d.id WHERE o.text='recognized' AND f.name='folder' AND d.summary='summary' AND n.content='portable'"
        ),
        1
    );
    assert_eq!(
        count(
            "SELECT COUNT(*) FROM promotion_candidates c JOIN page_versions v ON c.review_notes='snapshot_version_id:'||v.id
        JOIN provenance_ledger l ON l.promotion_candidate_id=c.id JOIN artifact_projections p ON p.projection_ref='kb_document:'||l.kb_document_id WHERE v.id!=37 AND l.quote_text='quote'"
        ),
        1
    );
    let after = b.snapshot();
    for (key, item) in a.snapshot().items {
        assert_eq!(
            serde_json::to_value(&after.items[&key]).unwrap(),
            serde_json::to_value(item).unwrap(),
            "{key}"
        );
    }
    let candidate = count("SELECT id FROM promotion_candidates");
    crate::artifact::review::rollback_suggested_change(b.conn(), candidate).unwrap();
    assert_eq!(
        count("SELECT COUNT(*) FROM pages WHERE compiled_truth='before'"),
        1
    );
}

#[test]
fn vectors_require_matching_model_dimensions_and_chunk_content() {
    use crate::kb::embedding_index as index;
    let (a, b) = (Brain::new(), Brain::new());
    a.seed();
    let dims = a.store.dimensions as i32;
    let model = &a.store.model;
    let idx = index::create_embedding_index(a.conn(), 42, "openai", model, dims, "vec0").unwrap();
    index::activate_index(a.conn(), idx).unwrap();
    index::upsert_node_embedding_for_index(
        a.conn(),
        47,
        idx,
        &vec![0.5; dims as usize],
        dims,
        model,
    )
    .unwrap();
    a.conn()
        .execute("INSERT INTO chunk_embeddings(chunk_id,embedding,dimensions,model) VALUES(85,zeroblob(?1*4),?1,?2)", params![dims, model])
        .unwrap();
    b.receive(a.snapshot());
    let mut snapshots = a.snapshot();
    let key = snapshots
        .items
        .keys()
        .find(|s| s.starts_with("vectors/"))
        .unwrap()
        .clone();
    let count = |table: &str| {
        b.conn()
            .query_row(&format!("SELECT count(*) FROM {table} WHERE dimensions=?1 AND model=?2 AND length(embedding)=?1*4"), params![dims, model], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap()
    };
    assert_eq!(count("kb_node_embeddings"), 1);
    assert_eq!(count("chunk_embeddings"), 1);
    assert_eq!(
        b.conn()
            .query_row("SELECT count(*) FROM chunks c JOIN pages p ON c.page_id=p.id WHERE c.embedded_at >= p.updated_at", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
    let mut incompatible = Store::new(&a.store.path, &a.store.kb, &Config::default());
    incompatible.dimensions += 1;
    assert!(!incompatible.compatible(&key));
    incompatible.dimensions -= 1;
    incompatible.model.push('X');
    assert!(!incompatible.compatible(&key));
    assert!(b.store.compatible(&key));
    b.conn()
        .execute_batch(
            "UPDATE kb_document_nodes SET content='manual'; DELETE FROM kb_node_embeddings;",
        )
        .unwrap();
    let item = snapshots.items.remove(&key);
    let result = b
        .snapshot()
        .apply(vec![Change {
            key: key.clone(),
            item,
            conflict: false,
        }])
        .unwrap();
    assert_eq!(result.deferred, [key]);
    assert_eq!(count("kb_node_embeddings"), 0);
    let key = snapshots
        .items
        .keys()
        .find(|s| s.starts_with("page_vectors/"))
        .unwrap()
        .clone();
    let result = b
        .snapshot()
        .apply(vec![Change {
            key,
            item: None,
            conflict: false,
        }])
        .unwrap();
    assert!(result.deferred.is_empty());
    assert_eq!(count("chunk_embeddings"), 0);
}

#[test]
fn scope_rename_conflict_invalid_owner_and_concurrent_write() {
    let (a, b) = (Brain::new(), Brain::new());
    a.seed();
    let pages = a.store.snapshot(&["pages".into()], &[]).unwrap();
    assert!(pages.items.keys().all(|k| k.starts_with("pages/")
        || k.starts_with("page_versions/")
        || k.starts_with("code_edges")));
    let key = pages
        .items
        .keys()
        .find(|k| k.starts_with("pages/"))
        .unwrap()
        .clone();
    b.receive(pages);
    let docs = a
        .store
        .snapshot(&["documents".into()], &["*".into()])
        .unwrap();
    assert!(!docs.items.keys().any(|k| k.starts_with("pages/")
        || k.starts_with("ocr/")
        || k.starts_with("parsed/")
        || k.starts_with("promotion_candidates/")));
    assert!(a
        .store
        .snapshot(&["documents".into()], &[])
        .unwrap()
        .items
        .is_empty());
    a.conn()
        .execute_batch(
            "UPDATE pages SET slug='notes/renamed'; UPDATE links SET from_slug='notes/renamed'",
        )
        .unwrap();
    let incoming = |conflict| Change {
        key: key.clone(),
        item: a.snapshot().items.remove(&key),
        conflict,
    };
    let stale = b.snapshot();
    b.conn()
        .execute_batch("UPDATE pages SET compiled_truth='offline'")
        .unwrap();
    assert!(stale.apply(vec![incoming(false)]).is_err());
    let mut invalid = incoming(false);
    invalid
        .item
        .as_mut()
        .unwrap()
        .tables
        .get_mut("tags")
        .unwrap()[0]["page_id"] = json!("another");
    assert_eq!(b.snapshot().apply(vec![invalid]).unwrap().deferred.len(), 1);
    let applied = b.snapshot().apply(vec![incoming(true)]).unwrap();
    assert_eq!(applied.conflicts.as_slice(), std::slice::from_ref(&key));
    let count = |sql: &str| b.conn().query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
    assert_eq!(count("SELECT count(*) FROM pages WHERE slug LIKE 'sync-conflicts/%' AND compiled_truth='offline'"), 1);
    assert_eq!(count("SELECT count(*) FROM pages p JOIN links l ON p.slug=l.from_slug WHERE p.slug='notes/renamed'"), 1);
    assert!(b
        .snapshot()
        .apply(vec![Change {
            key,
            item: None,
            conflict: false
        }])
        .unwrap()
        .deferred
        .is_empty());
    assert_eq!(
        count("SELECT count(*) FROM pages WHERE slug='notes/renamed'"),
        0
    );
}

#[test]
fn offline_imports_in_a_shared_library_match_and_ignore_local_row_numbers() {
    let (a, b) = (Brain::new(), Brain::new());
    a.conn()
        .execute_batch("INSERT INTO kb_libraries(id,name) VALUES(42,'shared')")
        .unwrap();
    b.receive(a.snapshot());
    for (brain, id) in [(&a, 70), (&b, 82)] {
        brain.conn().execute("INSERT INTO kb_folders(id,library_id,name) SELECT ?1,id,'folder' FROM kb_libraries", [id]).unwrap();
        brain
            .conn()
            .execute(
                "INSERT INTO kb_documents(id,library_id,folder_id,original_name,content_hash,extension,mime_type)
            SELECT ?1,library_id,id,'doc.txt','same-content','txt','text/plain' FROM kb_folders",
                [id + 2],
            )
            .unwrap();
    }
    let keys = |brain: &Brain| brain.snapshot().items.into_keys().collect::<Vec<_>>();
    assert_eq!(keys(&a), keys(&b));
    let mut snap = a.snapshot();
    let folder = snap
        .items
        .iter_mut()
        .find(|(k, _)| k.starts_with("kb_folders/"))
        .unwrap()
        .1;
    let row = &mut folder.tables.get_mut("kb_folders").unwrap()[0];
    row["parent_id"] = row["uid"].clone();
    let input = snap
        .items
        .into_iter()
        .map(|(key, item)| Change {
            key,
            item: Some(item),
            conflict: false,
        })
        .collect();
    let result = b.snapshot().apply(input).unwrap();
    assert_eq!(result.deferred.len(), 1);
    assert!(result.deferred[0].starts_with("kb_folders/"));
    b.snapshot().remember("idle".into());
    assert!(b.store.unchanged("idle"));
    b.conn()
        .execute("UPDATE kb_documents SET original_name='renamed.txt'", [])
        .unwrap();
    assert!(!b.store.unchanged("idle"));
    assert_eq!(keys(&a), keys(&b));
}

#[test]
fn search_metadata_and_media_use_local_targets() {
    use crate::kb::embedding_index as index;
    let (a, b) = (Brain::new(), Brain::new());
    a.seed();
    let path = a.store.kb.join("picture.jpg");
    std::fs::create_dir_all(&a.store.kb).unwrap();
    std::fs::write(&path, b"picture data").unwrap();
    a.conn()
        .execute(
            "UPDATE kb_media_assets SET storage_path=?1",
            [path.to_string_lossy()],
        )
        .unwrap();
    a.conn().execute_batch("INSERT INTO kb_search_eval_queries(library_id,query_text,expected_document_ids) VALUES(42,'review','[44]');
        INSERT INTO kb_search_feedback(document_id,node_id,rating,comment) VALUES(44,47,1,'yes');").unwrap();
    let idx = index::create_embedding_index(
        a.conn(),
        42,
        "openai",
        &a.store.model,
        a.store.dimensions as i32,
        "vec0",
    )
    .unwrap();
    index::activate_index(a.conn(), idx).unwrap();
    a.conn()
        .execute(
            "INSERT INTO kb_token_synonyms VALUES('cat','kitten',0.99,?1)",
            [idx],
        )
        .unwrap();
    let snap = a.snapshot();
    let key = snap
        .items
        .keys()
        .find(|k| k.starts_with("media/"))
        .unwrap()
        .clone();
    let hash = snap.items[&key].digest("media").unwrap().to_owned();
    b.receive(snap);
    b.store.install(&key, &path, &hash).unwrap();
    let installed: String = b
        .conn()
        .query_row("SELECT storage_path FROM kb_media_assets", [], |r| r.get(0))
        .unwrap();
    assert_eq!(std::fs::read(&installed).unwrap(), b"picture data");
    let count = |sql: &str| b.conn().query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
    assert_eq!(count("SELECT COUNT(*) FROM kb_documents d JOIN kb_search_eval_queries q ON q.expected_document_ids=json_array(d.id)"),1);
    assert_eq!(count("SELECT COUNT(*) FROM kb_search_feedback f JOIN kb_document_nodes n ON n.id=f.node_id AND n.document_id=f.document_id WHERE comment='yes'"),1);
    assert_eq!(
        count("SELECT COUNT(*) FROM kb_token_synonyms WHERE token='cat'"),
        1
    );
    assert!(b
        .snapshot()
        .apply(vec![Change {
            key,
            item: None,
            conflict: false
        }])
        .unwrap()
        .deferred
        .is_empty());
    assert!(!Path::new(&installed).exists());
    assert!(path.exists());
}

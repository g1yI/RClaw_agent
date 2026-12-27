//! 同步字段白名单。文件路径、服务地址、密钥引用、任务、日志和运行状态没有写入入口。
//! 外键在线上都是对象标识，传输包不携带本机行号。
use super::*;
use rusqlite::types::ValueRef;

pub(super) struct Spec {
    pub table: &'static str,
    pub columns: &'static str,
}

macro_rules! tables {
    ($($table:ident: $cols:literal),* $(,)?) => {
        pub(super) const TABLES: &[Spec] = &[$(Spec {table: stringify!($table), columns: $cols}),*];
    };
}

tables! {
    kb_libraries: "name sort_order created_at updated_at deleted_at raptor_enabled chunk_size chunk_overlap batch_max_documents batch_max_chunks search_profile rerank_enabled title_weight augmentation_enabled",
    kb_folders: "library_id parent_id name sort_order created_at updated_at",
    pages: "slug page_type title compiled_truth timeline frontmatter content_hash created_at updated_at deleted_at title_tokens compiled_truth_tokens timeline_tokens",
    tags: "page_id tag",
    raw_data: "page_id source data fetched_at",
    links: "from_slug to_slug link_type context link_source origin_slug origin_field direction created_at",
    timeline: "page_id date summary detail created_at",
    chunks: "page_id chunk_index chunk_text chunk_source token_count language symbol_name symbol_type start_line end_line parent_symbol_path symbol_name_qualified doc_comment chunk_text_tokens created_at",
    code_edges: "from_slug from_symbol from_symbol_qualified to_slug to_symbol to_symbol_qualified edge_type confidence context from_chunk_id to_chunk_id created_at",
    code_edges_symbol: "from_chunk_id from_symbol_qualified to_symbol_qualified edge_type created_at",
    page_versions: "page_id compiled_truth frontmatter title page_type snapshot_at",
    files: "page_slug filename mime_type size_bytes checksum created_at",
    kb_documents: "library_id folder_id original_name name_tokens file_size content_hash extension mime_type created_at updated_at modified_at document_date document_family_id version_label title deleted_at purged_at",
    kb_document_versions: "document_id created_at version_label char_count node_count index_status content_hash activated_at retired_at",
    kb_document_sections: "document_id parent_section_id title title_path heading_level section_order page_number source_start source_end content_summary created_at updated_at",
    kb_document_nodes: "library_id document_id version_id retired_at content content_tokens level parent_id chunk_order section_id title_path page_number source_start source_end embedding_text created_at updated_at",
    kb_media_assets: "library_id document_id version_id node_id page_number media_type alt_text ocr_text caption bbox_json mime_type byte_size sort_order created_at",
    kb_passage_spans: "library_id document_id node_id view_type passage_order source_start source_end content content_tokens quality_score created_at updated_at",
    kb_tables: "document_id version_id sheet_name headers column_count row_count created_at",
    kb_table_rows: "table_id row_index row_text row_tokens row_json created_at",
    kb_document_summaries: "document_id section_id summary_type summary_text summary_tokens model created_at",
    kb_document_ocr_pages: "document_id page_number processing_run_id status provider model text markdown layout_json confidence ocr_page_width ocr_page_height created_at updated_at",
    kb_document_ocr_blocks: "document_id page_number processing_run_id block_index label bbox_json content plain_text source created_at",
    source_artifacts: "artifact_uid sha256 original_name extension mime_type size_bytes canonical_slug status created_at updated_at deleted_at purged_at",
    artifact_occurrences: "occurrence_uid artifact_id source_kind original_name intent target_slug page_slug library_id folder_id status stale_reason created_at updated_at",
    promotion_candidates: "artifact_id occurrence_id kb_document_id kb_node_id candidate_type target_slug target_field title proposed_payload evidence_json confidence risk_level status reviewer review_notes applied_at candidate_fingerprint created_at updated_at",
    artifact_projections: "artifact_id occurrence_id projection_type projection_key projection_ref status version_hash stale_reason superseded_by metadata_json created_at updated_at",
    provenance_ledger: "artifact_id occurrence_id kb_document_id kb_node_id promotion_candidate_id brain_slug brain_field fact_hash quote_text quote_start quote_end page_number confidence status stale_reason created_at updated_at",
    artifact_events: "artifact_id occurrence_id event_type actor payload_json created_at",
    kb_sources: "library_id source_type display_name created_at",
    kb_source_items: "source_id document_id content_hash file_size created_at",
    kb_search_eval_queries: "library_id query_text query_type expected_document_ids notes created_at",
    kb_search_feedback: "document_id node_id rating comment created_at",
}

pub(super) const DETAILS: &str = "summary keywords entity_names word_total split_total normalized_content_hash simhash document_granularity content_char_count content_token_count page_count section_count chunk_strategy current_version_id";
pub(super) const OCR: &str = "ocr_status ocr_text_coverage";

pub(super) fn reference(table: &str, field: &str) -> Option<&'static str> {
    Some(match field {
        "library_id" => "kb_libraries",
        "folder_id" => "kb_folders",
        "parent_id" if table == "kb_folders" => "kb_folders",
        "parent_id" | "node_id" | "kb_node_id" => "kb_document_nodes",
        "page_id" => "pages",
        "from_chunk_id" | "to_chunk_id" => "chunks",
        "document_id" | "kb_document_id" => "kb_documents",
        "version_id" | "current_version_id" => "kb_document_versions",
        "section_id" | "parent_section_id" => "kb_document_sections",
        "table_id" => "kb_tables",
        "artifact_id" => "source_artifacts",
        "occurrence_id" => "artifact_occurrences",
        "superseded_by" => "artifact_projections",
        "promotion_candidate_id" => "promotion_candidates",
        "source_id" => "kb_sources",
        _ => return None,
    })
}

// 不把每段正文、每个向量单独写成日志。文档解析结果整版提交，跨端不会读到半版索引。
pub(super) fn section(table: &str) -> &str {
    match table {
        "tags" | "raw_data" | "links" | "timeline" | "chunks" => "pages",
        "kb_document_versions"
        | "kb_document_sections"
        | "kb_document_nodes"
        | "kb_passage_spans"
        | "kb_media_assets"
        | "kb_tables"
        | "kb_table_rows"
        | "kb_document_summaries" => "parsed",
        "kb_document_ocr_pages" | "kb_document_ocr_blocks" => "ocr",
        t => t,
    }
}

pub(super) fn uid(conn: &Connection, table: &str, id: i64) -> Result<Option<String>> {
    Ok(conn
        .prepare_cached("SELECT uid FROM replica_key WHERE kind=?1 AND local_id=?2")?
        .query_row(params![table, id], |r| r.get(0))
        .optional()?)
}

pub(super) fn local(conn: &Connection, table: &str, uid: &str) -> Result<Option<i64>> {
    Ok(conn
        .prepare_cached("SELECT local_id FROM replica_key WHERE kind=?1 AND uid=?2")?
        .query_row(params![table, uid], |r| r.get(0))
        .optional()?)
}

pub(super) fn valid_id(id: &str) -> bool {
    matches!(id.len(), 32 | 64)
        && id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

pub(super) fn sql_row(row: &rusqlite::Row<'_>, fields: &str) -> rusqlite::Result<Value> {
    let mut object = serde_json::Map::new();
    for (i, key) in fields.split_whitespace().enumerate() {
        let v = match row.get_ref(i + 1)? {
            ValueRef::Null => Value::Null,
            ValueRef::Integer(i) => Value::from(i),
            ValueRef::Real(f) => Value::from(f),
            _ => Value::String(row.get(i + 1)?),
        };
        object.insert(key.into(), v);
    }
    Ok(Value::Object(object))
}

/// 投影引用和审核回滚的版本号也嵌在文本里，不能直接复制。
pub(super) fn translate(
    conn: &Connection,
    table: &str,
    row: &mut Value,
    outbound: bool,
) -> Result<()> {
    let convert = |target: &str, id: &str| -> Result<String> {
        if outbound {
            let key = uid(conn, target, id.parse().unwrap_or(-1))?;
            Ok(key.unwrap_or_default())
        } else {
            Ok(local(conn, target, id)?
                .ok_or_else(|| invalid("知识关联的目标尚未到达"))?
                .to_string())
        }
    };
    if table == "kb_search_eval_queries" {
        // 评测问题里嵌入的文档行号必须转换，不能直接套用另一端的自增主键。
        let ids = field(row, "expected_document_ids");
        let expected = if outbound {
            let mut keys = Vec::new();
            for id in serde_json::from_str::<Vec<i64>>(ids).unwrap_or_default() {
                if let Some(key) = uid(conn, "kb_documents", id)? {
                    keys.push(key);
                }
            }
            json!(keys)
        } else {
            let mut docs = Vec::new();
            let keys = serde_json::from_str::<Vec<String>>(ids)
                .map_err(|_| invalid("评测问题文档列表无效"))?;
            for key in keys {
                let id = local(conn, "kb_documents", &key)?
                    .ok_or_else(|| invalid("评测文档尚未到达"))?;
                if !conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM kb_documents WHERE id=?1 AND library_id=?2)",
                    params![id, local(conn, "kb_libraries", field(row, "library_id"))?],
                    |r| r.get::<_, bool>(0),
                )? {
                    return Err(invalid("评测文档归属错误"));
                }
                docs.push(id);
            }
            json!(docs)
        };
        row["expected_document_ids"] = Value::String(expected.to_string());
    }
    if table == "artifact_projections" {
        // 回滚需从投影找到审核候选。只带该标识，不透传其他设备的私有元数据。
        let mut metadata = json!({});
        if let Ok(raw) = serde_json::from_str::<Value>(field(row, "metadata_json")) {
            if outbound {
                if let Some(id) = raw["candidate_id"].as_i64() {
                    if let Some(candidate) = uid(conn, "promotion_candidates", id)? {
                        metadata["candidate_id"] = json!(candidate);
                    }
                }
            } else if let Some(key) = raw["candidate_id"].as_str() {
                let id = local(conn, "promotion_candidates", key)?
                    .ok_or_else(|| invalid("审核记录未到达"))?;
                metadata["candidate_id"] = json!(id);
            }
        }
        row["metadata_json"] = Value::String(metadata.to_string());
        for (field, prefix, target) in [
            ("projection_key", "library:", "kb_libraries"),
            ("projection_ref", "kb_document:", "kb_documents"),
            ("projection_ref", "file:", "files"),
        ] {
            if let Some(id) = row[field].as_str().and_then(|v| v.strip_prefix(prefix)) {
                let mapped = convert(target, id)?;
                row[field] = Value::String(format!("{prefix}{mapped}"));
            }
        }
    }
    if matches!(table, "promotion_candidates" | "artifact_events") {
        let column = if table == "promotion_candidates" {
            "evidence_json"
        } else {
            "payload_json"
        };
        let mut object =
            serde_json::from_str::<Value>(field(row, column)).unwrap_or_else(|_| json!({}));
        if let Some(map) = object.as_object_mut() {
            if table == "artifact_events" {
                map.retain(|name, _| {
                    matches!(
                        name.as_str(),
                        "kb_document_id"
                            | "previous_artifact_id"
                            | "old_proj_id"
                            | "new_proj_id"
                            | "candidate_id"
                            | "type"
                            | "sha256"
                            | "original_name"
                            | "source_kind"
                            | "intent"
                    )
                });
            }
            for (key, target) in [
                ("kb_document_id", "kb_documents"),
                ("kb_node_id", "kb_document_nodes"),
                ("previous_artifact_id", "source_artifacts"),
                ("old_proj_id", "artifact_projections"),
                ("new_proj_id", "artifact_projections"),
                ("candidate_id", "promotion_candidates"),
            ] {
                if let Some(value) = map.get_mut(key) {
                    *value = if outbound {
                        match value.as_i64() {
                            Some(n) => json!(uid(conn, target, n)?),
                            None => Value::Null,
                        }
                    } else {
                        match value.as_str() {
                            Some(id) => json!(local(conn, target, id)?
                                .ok_or_else(|| invalid("审核证据尚未到达"))?),
                            None => Value::Null,
                        }
                    };
                }
            }
        } else if table == "artifact_events" {
            object = json!({});
        }
        object.sort_all_objects();
        row[column] = json!(object.to_string());
    }
    if table == "promotion_candidates" {
        if !field(row, "candidate_fingerprint").is_empty() {
            // 本机唯一索引把 artifact_id 作为摘要输入，跨端需要重新计算。
            let fingerprint = if outbound {
                "generated".into()
            } else {
                let artifact = local(conn, "source_artifacts", field(row, "artifact_id"))?
                    .ok_or_else(|| invalid("来源未到达"))?;
                let typ = field(row, "candidate_type")
                    .parse()
                    .map_err(|_| invalid("未知审核类型"))?;
                crate::artifact::promotion::compute_candidate_fingerprint(
                    artifact,
                    &typ,
                    field(row, "target_slug"),
                    field(row, "target_field"),
                    field(row, "proposed_payload"),
                )
            };
            row["candidate_fingerprint"] = Value::String(fingerprint);
        }
        let notes = row["review_notes"].as_str().unwrap_or_default();
        let mut translated = Vec::new();
        for line in notes.split('\n') {
            if let Some(id) = line.strip_prefix("snapshot_version_id:") {
                let id = convert("page_versions", id)?;
                if !id.is_empty() {
                    translated.push(format!("snapshot_version_id:{id}"));
                }
            } else {
                translated.push(line.to_string());
            }
        }
        row["review_notes"] = Value::String(translated.join("\n"));
    }
    Ok(())
}

pub(super) fn encode(conn: &Connection, table: &str, fields: &str, row: &mut Value) -> Result<()> {
    for col in fields.split_whitespace() {
        if let (Some(target), Some(id)) = (reference(table, col), row[col].as_i64()) {
            row[col] = uid(conn, target, id)?
                .map(Value::String)
                .unwrap_or(Value::Null);
        }
    }
    translate(conn, table, row, true)
}

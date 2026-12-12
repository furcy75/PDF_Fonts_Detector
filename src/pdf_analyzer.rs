//! Analyse PDF agrégée multi-PDF (`GlobalFontRegistry`) + extraction complète, partielle et fusionnée.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use lopdf::{Dictionary, Document, Object, ObjectId};
use ttf_parser::Face;

use crate::font_merger::merge_truetype_subsets;
use crate::models::{
    AggregatedFont, EmbeddedFontCandidate, ExtractionMode, FontActionResult, GlobalFontRegistry,
    InstallStatus, UnicodeCoverage,
};
use crate::normalizer::{normalize_key, normalize_style_key, parse_pdf_font_name, sanitize_filename};
use crate::subset_vault::{hash_stream_bytes, SubsetVault};

/// Limite de sécurité lors de la décompression d'un flux de police (32 Mo).
const MAX_FONT_STREAM_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone)]
struct InspectedStream {
    stream_id: ObjectId,
    extension: String,
    is_complete: bool,
    glyph_count: u16,
    coverage: UnicodeCoverage,
    stream_hash: String,
    raw_bytes: Vec<u8>,
}

fn resolve_dict<'a>(doc: &'a Document, obj: &'a Object) -> Option<&'a Dictionary> {
    match obj {
        Object::Dictionary(d) => Some(d),
        Object::Reference(id) => doc.get_object(*id).ok().and_then(|o| o.as_dict().ok()),
        _ => None,
    }
}

fn object_name_to_string(obj: &Object) -> Option<String> {
    match obj {
        Object::Name(bytes) => Some(String::from_utf8_lossy(bytes).to_string()),
        Object::String(bytes, _) => Some(String::from_utf8_lossy(bytes).to_string()),
        _ => None,
    }
}

fn read_stream_bytes(doc: &Document, id: ObjectId) -> Option<Vec<u8>> {
    let stream = doc.get_object(id).ok()?.as_stream().ok()?;
    match stream.decompressed_content() {
        Ok(bytes) if bytes.len() <= MAX_FONT_STREAM_BYTES => Some(bytes),
        Err(_) if stream.content.len() <= MAX_FONT_STREAM_BYTES => Some(stream.content.clone()),
        _ => None,
    }
}

/// Analyse un flux binaire TrueType/OpenType via `ttf-parser` :
/// conserve TOUJOURS le flux (même subset !) et calcule sa couverture Unicode complète.
fn inspect_font_stream_coverage(bytes: &[u8], has_subset_prefix: bool) -> Option<(bool, u16, UnicodeCoverage)> {
    let face = Face::parse(bytes, 0).ok()?;
    let glyph_count = face.number_of_glyphs();
    let mut codepoints = BTreeSet::new();

    if let Some(cmap) = face.tables().cmap {
        for subtable in cmap.subtables {
            if subtable.is_unicode() {
                subtable.codepoints(|cp| {
                    if let Some(gid) = subtable.glyph_index(cp) {
                        if gid.0 != 0 {
                            codepoints.insert(cp);
                        }
                    }
                });
            }
        }
    } else {
        // Fallback ASCII si cmap non-standard
        for ch in (' '..='~') {
            if face.glyph_index(ch).is_some() {
                codepoints.insert(ch as u32);
            }
        }
    }

    let coverage = UnicodeCoverage::from_codepoints(codepoints);
    let is_complete = if has_subset_prefix {
        false
    } else {
        coverage.is_complete_alphabet() || glyph_count >= 180
    };

    Some((is_complete, glyph_count, coverage))
}

/// Inspecte `/FontDescriptor` (directement ou via `/DescendantFonts` pour Type0)
/// et retourne `(has_embedded_stream, Option<InspectedStream>)` SANS rejeter les subsets.
fn inspect_font_descriptor(
    doc: &Document,
    font_dict: &Dictionary,
    has_subset_prefix: bool,
    cache: &mut HashMap<ObjectId, (bool, Option<InspectedStream>)>,
) -> (bool, Option<InspectedStream>) {
    let descriptor_obj = if let Ok(fd) = font_dict.get(b"FontDescriptor") {
        Some(fd)
    } else if let Ok(desc_arr) = font_dict.get(b"DescendantFonts") {
        let arr = match desc_arr {
            Object::Array(a) => Some(a),
            Object::Reference(id) => doc.get_object(*id).ok().and_then(|o| o.as_array().ok()),
            _ => None,
        };
        arr.and_then(|a| a.first())
            .and_then(|first| resolve_dict(doc, first))
            .and_then(|cid_dict| cid_dict.get(b"FontDescriptor").ok())
    } else {
        None
    };

    let Some(desc_obj) = descriptor_obj else {
        return (false, None);
    };
    let Some(desc_dict) = resolve_dict(doc, desc_obj) else {
        return (false, None);
    };

    let candidates: [(&[u8], &str); 3] = [
        (b"FontFile2", "ttf"),
        (b"FontFile3", "otf"),
        (b"FontFile", "pfb"),
    ];

    for (key, default_ext) in candidates {
        if let Ok(file_ref) = desc_dict.get(key) {
            let Ok(stream_id) = file_ref.as_reference() else {
                return (true, None);
            };
            if let Some(cached) = cache.get(&stream_id) {
                return cached.clone();
            }

            let result = if default_ext == "ttf" || default_ext == "otf" {
                if let Some(bytes) = read_stream_bytes(doc, stream_id) {
                    let ext = if bytes.starts_with(b"OTTO") {
                        "otf".to_string()
                    } else if bytes.starts_with(&[0x00, 0x01, 0x00, 0x00])
                        || bytes.starts_with(b"true")
                    {
                        "ttf".to_string()
                    } else {
                        default_ext.to_string()
                    };

                    if let Some((is_complete, glyph_count, coverage)) =
                        inspect_font_stream_coverage(&bytes, has_subset_prefix)
                    {
                        let stream_hash = hash_stream_bytes(&bytes);
                        (
                            true,
                            Some(InspectedStream {
                                stream_id,
                                extension: ext,
                                is_complete,
                                glyph_count,
                                coverage,
                                stream_hash,
                                raw_bytes: bytes,
                            }),
                        )
                    } else {
                        (true, None)
                    }
                } else {
                    (true, None)
                }
            } else {
                (true, None)
            };

            cache.insert(stream_id, result.clone());
            return result;
        }
    }

    (false, None)
}

/// Parcourt un dictionnaire `/Resources` et récursivement ses `/XObject` (Form XObjects).
fn collect_fonts_from_resources(
    doc: &Document,
    resources: &Dictionary,
    visited_xobjects: &mut HashSet<ObjectId>,
    out_font_dicts: &mut Vec<(Option<ObjectId>, Dictionary)>,
) {
    if let Ok(fonts_obj) = resources.get(b"Font") {
        if let Some(fonts_dict) = resolve_dict(doc, fonts_obj) {
            for (_font_key, font_val) in fonts_dict.iter() {
                let obj_id = font_val.as_reference().ok();
                if let Some(fdict) = resolve_dict(doc, font_val) {
                    out_font_dicts.push((obj_id, fdict.clone()));
                }
            }
        }
    }

    if let Ok(xobj_entry) = resources.get(b"XObject") {
        if let Some(xobjs_dict) = resolve_dict(doc, xobj_entry) {
            for (_name, xobj_val) in xobjs_dict.iter() {
                if let Ok(xid) = xobj_val.as_reference() {
                    if !visited_xobjects.insert(xid) {
                        continue;
                    }
                    if let Ok(Object::Stream(stream)) = doc.get_object(xid) {
                        let is_form = stream
                            .dict
                            .get(b"Subtype")
                            .ok()
                            .and_then(object_name_to_string)
                            .is_some_and(|s| s == "Form");
                        if is_form {
                            if let Ok(sub_res) = stream.dict.get(b"Resources") {
                                if let Some(sub_res_dict) = resolve_dict(doc, sub_res) {
                                    collect_fonts_from_resources(
                                        doc,
                                        sub_res_dict,
                                        visited_xobjects,
                                        out_font_dicts,
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Analyse et agrège un ou plusieurs fichiers PDF dans un `GlobalFontRegistry` (existant ou nouveau),
/// tout en enrichissant et alimentant le coffre persistant `SubsetVault`.
pub fn ingest_pdfs_into_registry<F>(
    registry: &mut GlobalFontRegistry,
    new_pdf_paths: &[PathBuf],
    vault: &mut SubsetVault,
    mut on_progress: F,
) where
    F: FnMut(usize, usize, &str),
{
    let mut merged: HashMap<(String, String), AggregatedFont> = registry
        .fonts
        .drain(..)
        .map(|f| ((f.family_key.clone(), f.style_key.clone()), f))
        .collect();

    let total_files = new_pdf_paths.len().max(1);

    for (idx, path) in new_pdf_paths.iter().enumerate() {
        let filename = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("document.pdf")
            .to_string();
        on_progress(idx + 1, total_files, &format!("Analyzing {filename}…"));

        if registry.pdf_paths.contains(path) {
            continue;
        }

        if !path.is_file() {
            registry
                .errors
                .push(format!("File not found: {}", path.display()));
            continue;
        }

        let doc = match Document::load(path) {
            Ok(d) => d,
            Err(err) => {
                registry
                    .errors
                    .push(format!("Cannot open {filename}: {err}"));
                continue;
            }
        };

        if doc.is_encrypted() {
            registry
                .errors
                .push(format!("PDF {filename} is password-protected."));
            continue;
        }

        registry.pdf_paths.push(path.clone());
        let pages = doc.get_pages();
        registry.total_pages += pages.len();

        let mut stream_cache: HashMap<ObjectId, (bool, Option<InspectedStream>)> = HashMap::new();

        for (page_num, page_id) in pages {
            let mut page_fonts = Vec::new();
            let mut visited_xobjects = HashSet::new();

            if let Ok((direct_res, res_ids)) = doc.get_page_resources(page_id) {
                if let Some(res_dict) = direct_res {
                    collect_fonts_from_resources(
                        &doc,
                        res_dict,
                        &mut visited_xobjects,
                        &mut page_fonts,
                    );
                }
                for rid in res_ids {
                    if let Ok(Object::Dictionary(res_dict)) = doc.get_object(rid) {
                        collect_fonts_from_resources(
                            &doc,
                            res_dict,
                            &mut visited_xobjects,
                            &mut page_fonts,
                        );
                    }
                }
            }

            for (_font_obj_id, font_dict) in page_fonts {
                let raw_name = font_dict
                    .get(b"BaseFont")
                    .ok()
                    .and_then(object_name_to_string)
                    .or_else(|| {
                        font_dict
                            .get(b"Name")
                            .ok()
                            .and_then(object_name_to_string)
                    })
                    .unwrap_or_default();

                if raw_name.is_empty() {
                    continue;
                }

                let font_type = font_dict
                    .get(b"Subtype")
                    .ok()
                    .and_then(object_name_to_string)
                    .unwrap_or_else(|| "Unknown".to_string());

                let parsed = parse_pdf_font_name(&raw_name);
                let family_key = normalize_key(&parsed.family);
                let style_key = normalize_style_key(&parsed.style);
                let reg_key = format!("{family_key}__{style_key}");

                let (has_embedded, inspected_opt) = inspect_font_descriptor(
                    &doc,
                    &font_dict,
                    parsed.has_subset_prefix,
                    &mut stream_cache,
                );

                // Construire le candidat embarqué (et sauvegarder dans le coffre persistant!)
                let new_candidate = inspected_opt.map(|info| {
                    let mut cand = EmbeddedFontCandidate {
                        source_pdf: path.clone(),
                        source_label: filename.clone(),
                        stream_obj: Some(info.stream_id),
                        cached_file: None,
                        extension: info.extension,
                        glyph_count: info.glyph_count,
                        is_complete: info.is_complete,
                        is_from_vault: false,
                        coverage: info.coverage,
                        stream_hash: info.stream_hash,
                    };
                    // Garder automatiquement ce flux dans le coffre persistant pour les prochaines sessions !
                    cand.cached_file = vault.store_candidate(&reg_key, &cand, &info.raw_bytes);
                    cand
                });

                let dedup_key = (family_key.clone(), style_key.clone());
                let entry = merged.entry(dedup_key).or_insert_with(|| AggregatedFont {
                    family_key: family_key.clone(),
                    style_key: style_key.clone(),
                    raw_name: raw_name.clone(),
                    clean_name: parsed.clean_name.clone(),
                    family: parsed.family.clone(),
                    style: parsed.style.clone(),
                    font_type: font_type.clone(),
                    source_pdfs: Vec::new(),
                    pages: Vec::new(),
                    candidates: Vec::new(),
                    merged_coverage: UnicodeCoverage::default(),
                    has_any_embedded_stream: false,
                    install_status: InstallStatus::Missing,
                    matched_system_font: None,
                    catalog_match: None,
                    downloaded_files: Vec::new(),
                    selected: false,
                });

                if !entry.source_pdfs.contains(path) {
                    entry.source_pdfs.push(path.clone());
                }
                if !entry.pages.contains(&page_num) {
                    entry.pages.push(page_num);
                }
                if has_embedded {
                    entry.has_any_embedded_stream = true;
                }
                if let Some(cand) = new_candidate {
                    if !entry
                        .candidates
                        .iter()
                        .any(|c| c.stream_hash == cand.stream_hash)
                    {
                        entry.candidates.push(cand);
                    }
                }
            }
        }
    }

    // Enrichir chaque police avec les subsets conservés dans le coffre persistant (sessions précédentes)
    for font in merged.values_mut() {
        let reg_key = font.registry_key();
        for vault_cand in vault.load_candidates_for(&reg_key) {
            if !font
                .candidates
                .iter()
                .any(|c| c.stream_hash == vault_cand.stream_hash)
            {
                font.candidates.push(vault_cand);
            }
        }
        font.recompute_merged_coverage();
    }

    let mut fonts: Vec<AggregatedFont> = merged.into_values().collect();
    fonts.sort_by(|a, b| {
        a.family
            .to_lowercase()
            .cmp(&b.family.to_lowercase())
            .then_with(|| a.style.to_lowercase().cmp(&b.style.to_lowercase()))
    });

    registry.fonts = fonts;
}

/// Charge les octets bruts d'un candidat (depuis son fichier dans le coffre, ou directement depuis le PDF).
fn load_candidate_bytes(cand: &EmbeddedFontCandidate) -> Option<Vec<u8>> {
    if let Some(ref cached) = cand.cached_file {
        if let Ok(bytes) = std::fs::read(cached) {
            if !bytes.is_empty() {
                return Some(bytes);
            }
        }
    }
    let stream_id = cand.stream_obj?;
    let doc = Document::load(&cand.source_pdf).ok()?;
    read_stream_bytes(&doc, stream_id)
}

/// Extrait une police (complète, fusionnée multi-PDF/coffre, ou partielle subset) vers `output_dir`.
pub fn extract_embedded_font(
    font_info: &AggregatedFont,
    requested_mode: Option<ExtractionMode>,
    output_dir: &Path,
) -> FontActionResult {
    let display = font_info.display_name();
    let Some(mode) = requested_mode.or_else(|| font_info.extraction_mode()) else {
        return FontActionResult {
            font_name: display,
            success: false,
            message: "No extractable embedded TrueType/OpenType stream found in loaded PDFs."
                .to_string(),
            files: Vec::new(),
        };
    };

    let family_dir = output_dir.join(sanitize_filename(&font_info.family));
    if let Err(err) = std::fs::create_dir_all(&family_dir) {
        return FontActionResult {
            font_name: display,
            success: false,
            message: format!("Cannot create output directory: {err}"),
            files: Vec::new(),
        };
    }

    let stem = sanitize_filename(&font_info.clean_name);

    // Cas 1 : Un candidat unique est déjà complet
    if mode == ExtractionMode::Full {
        if let Some(complete_cand) = font_info.candidates.iter().find(|c| c.is_complete) {
            if let Some(bytes) = load_candidate_bytes(complete_cand) {
                if Face::parse(&bytes, 0).is_ok() {
                    let ext = if bytes.starts_with(b"OTTO") {
                        "otf"
                    } else {
                        complete_cand.extension.as_str()
                    };
                    let target = family_dir.join(format!("{stem}.{ext}"));
                    if let Err(err) = std::fs::write(&target, &bytes) {
                        return FontActionResult {
                            font_name: display,
                            success: false,
                            message: format!("Write error: {err}"),
                            files: Vec::new(),
                        };
                    }
                    return FontActionResult {
                        font_name: display,
                        success: true,
                        message: format!(
                            "Full font extracted ({} glyphs) -> {}",
                            complete_cand.glyph_count,
                            target.file_name().and_then(|s| s.to_str()).unwrap_or("font")
                        ),
                        files: vec![target],
                    };
                }
            }
        }
    }

    // Cas 2 : Fusion TrueType multi-subsets (pour ExtractionMode::Full ou MergedSubset)
    if matches!(mode, ExtractionMode::Full | ExtractionMode::MergedSubset)
        && font_info.can_merge_truetype_subsets()
    {
        let tt_binaries: Vec<Vec<u8>> = font_info
            .truetype_candidates()
            .into_iter()
            .filter_map(load_candidate_bytes)
            .collect();

        if tt_binaries.len() >= 2 {
            if let Ok(merged) = merge_truetype_subsets(&tt_binaries) {
                let filename = if mode == ExtractionMode::Full {
                    format!("{stem}.ttf")
                } else {
                    format!("{stem}_merged_subset.ttf")
                };
                let target = family_dir.join(&filename);
                if let Err(err) = std::fs::write(&target, &merged.bytes) {
                    return FontActionResult {
                        font_name: display,
                        success: false,
                        message: format!("Write error: {err}"),
                        files: Vec::new(),
                    };
                }
                let kind_label = if mode == ExtractionMode::Full {
                    "Full font reconstructed by merging subsets"
                } else {
                    "Partial merged subset"
                };
                return FontActionResult {
                    font_name: display,
                    success: true,
                    message: format!(
                        "{kind_label}: {} glyphs / {} chars ({} sources) -> {filename}",
                        merged.total_glyphs, merged.total_codepoints, merged.merged_sources
                    ),
                    files: vec![target],
                };
            }
        }
    }

    // Cas 3 : Extraction partielle (ou fallback sur le candidat le plus riche)
    let Some(best) = font_info.best_single_candidate() else {
        return FontActionResult {
            font_name: display,
            success: false,
            message: "No valid embedded font candidate found.".to_string(),
            files: Vec::new(),
        };
    };

    let Some(bytes) = load_candidate_bytes(best) else {
        return FontActionResult {
            font_name: display,
            success: false,
            message: "Unable to read embedded font binary stream.".to_string(),
            files: Vec::new(),
        };
    };

    if Face::parse(&bytes, 0).is_err() {
        return FontActionResult {
            font_name: display,
            success: false,
            message: "Embedded binary stream is not a valid TrueType/OpenType font.".to_string(),
            files: Vec::new(),
        };
    }

    let ext = if bytes.starts_with(b"OTTO") {
        "otf"
    } else if !best.extension.is_empty() {
        best.extension.as_str()
    } else {
        "ttf"
    };

    let filename = if best.is_complete {
        format!("{stem}.{ext}")
    } else {
        format!("{stem}_subset.{ext}")
    };
    let target = family_dir.join(&filename);
    if let Err(err) = std::fs::write(&target, &bytes) {
        return FontActionResult {
            font_name: display,
            success: false,
            message: format!("Write error: {err}"),
            files: Vec::new(),
        };
    }

    let msg = if best.is_complete {
        format!("Full font extracted ({} glyphs) -> {filename}", best.glyph_count)
    } else {
        format!(
            "Partial subset: {} glyphs / {} chars ({}% ASCII) -> {filename}",
            best.glyph_count,
            best.coverage.total_mapped(),
            best.coverage.basic_ascii_percent()
        )
    };

    FontActionResult {
        font_name: display,
        success: true,
        message: msg,
        files: vec![target],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lopdf::{dictionary, Stream};

    fn make_pdf_with_font(base_font: &str, ttf_bytes: Option<&[u8]>, out_path: &Path) {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();

        let font_id = if let Some(bytes) = ttf_bytes {
            let stream = Stream::new(dictionary! { "Length1" => bytes.len() as i64 }, bytes.to_vec());
            let stream_id = doc.add_object(stream);
            let desc_id = doc.add_object(dictionary! {
                "Type" => "FontDescriptor",
                "FontName" => base_font,
                "FontFile2" => stream_id,
            });
            doc.add_object(dictionary! {
                "Type" => "Font",
                "Subtype" => "TrueType",
                "BaseFont" => base_font,
                "FontDescriptor" => desc_id,
            })
        } else {
            doc.add_object(dictionary! {
                "Type" => "Font",
                "Subtype" => "Type1",
                "BaseFont" => base_font,
            })
        };

        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
        });
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
            "Resources" => resources_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        doc.save(out_path).expect("save test pdf");
    }

    #[test]
    fn test_multi_pdf_aggregation_and_dedup() {
        let tmp_vault_dir = std::env::temp_dir().join("pdf_fonts_detector_agg_vault");
        let _ = std::fs::remove_dir_all(&tmp_vault_dir);
        let mut vault = SubsetVault::load_at(tmp_vault_dir.clone());

        let pdf1 = std::env::temp_dir().join("pdf_fonts_detector_agg_1.pdf");
        let pdf2 = std::env::temp_dir().join("pdf_fonts_detector_agg_2.pdf");
        make_pdf_with_font("ABCDEF+Helvetica-Bold", None, &pdf1);
        make_pdf_with_font("XYZQRS+Helvetica-Bold", None, &pdf2);

        let mut registry = GlobalFontRegistry::default();
        ingest_pdfs_into_registry(
            &mut registry,
            &[pdf1.clone(), pdf2.clone()],
            &mut vault,
            |_, _, _| {},
        );

        let _ = std::fs::remove_file(&pdf1);
        let _ = std::fs::remove_file(&pdf2);
        let _ = std::fs::remove_dir_all(&tmp_vault_dir);

        assert_eq!(registry.pdf_paths.len(), 2);
        assert_eq!(registry.fonts.len(), 1);
        assert_eq!(registry.fonts[0].family, "Helvetica");
        assert_eq!(registry.fonts[0].style, "Bold");
        assert_eq!(registry.fonts[0].source_pdfs.len(), 2);
    }
}

//! Coffre persistant de sous-ensembles (Subsets) conservés d'une utilisation à l'autre.
//!
//! Chaque flux binaire embarqué (.ttf / .otf) rencontré dans un PDF est enregistré
//! dans `data_local_dir/pdf-fonts-detector/subset_vault/<family>__<style>/`
//! afin de pouvoir fusionner automatiquement les glyphes avec les PDF importés ultérieurement.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::models::{EmbeddedFontCandidate, UnicodeCoverage};
use crate::normalizer::sanitize_filename;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct VaultEntryMeta {
    stream_hash: String,
    extension: String,
    glyph_count: u16,
    is_complete: bool,
    source_label: String,
    coverage: UnicodeCoverage,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct VaultIndex {
    /// Clé `<family_key>__<style_key>` -> liste des métadonnées stockées
    entries: HashMap<String, Vec<VaultEntryMeta>>,
}

#[derive(Debug, Clone)]
pub struct SubsetVault {
    root_dir: PathBuf,
    index: VaultIndex,
}

/// Empreinte rapide FNV-1a 64-bit pour dédoublonner les flux binaires identiques sans dépendance externe.
pub fn hash_stream_bytes(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}_{}", bytes.len())
}

impl SubsetVault {
    pub fn default_root_dir() -> PathBuf {
        dirs::data_local_dir()
            .unwrap_or_else(|| dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")))
            .join("pdf-fonts-detector")
            .join("subset_vault")
    }

    pub fn load() -> Self {
        Self::load_at(Self::default_root_dir())
    }

    pub fn load_at(root_dir: PathBuf) -> Self {
        let index_path = root_dir.join("index.json");
        let index = std::fs::read_to_string(&index_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Self { root_dir, index }
    }

    pub fn save_index(&self) {
        let _ = std::fs::create_dir_all(&self.root_dir);
        let index_path = self.root_dir.join("index.json");
        if let Ok(json) = serde_json::to_string_pretty(&self.index) {
            let _ = std::fs::write(index_path, json);
        }
    }

    fn font_file_path(&self, registry_key: &str, stream_hash: &str, ext: &str) -> PathBuf {
        self.root_dir
            .join(sanitize_filename(registry_key))
            .join(format!("{stream_hash}.{ext}"))
    }

    /// Enregistre un flux binaire de police embarquée dans le coffre persistant (idempotent par empreinte).
    /// Retourne le chemin du fichier enregistré dans le coffre.
    pub fn store_candidate(
        &mut self,
        registry_key: &str,
        candidate: &EmbeddedFontCandidate,
        raw_bytes: &[u8],
    ) -> Option<PathBuf> {
        if raw_bytes.is_empty() {
            return None;
        }
        let target_path =
            self.font_file_path(registry_key, &candidate.stream_hash, &candidate.extension);

        if let Some(parent) = target_path.parent() {
            if std::fs::create_dir_all(parent).is_err() {
                return None;
            }
        }
        if !target_path.is_file() && std::fs::write(&target_path, raw_bytes).is_err() {
            return None;
        }

        let bucket = self
            .index
            .entries
            .entry(registry_key.to_string())
            .or_default();
        if !bucket.iter().any(|e| e.stream_hash == candidate.stream_hash) {
            bucket.push(VaultEntryMeta {
                stream_hash: candidate.stream_hash.clone(),
                extension: candidate.extension.clone(),
                glyph_count: candidate.glyph_count,
                is_complete: candidate.is_complete,
                source_label: candidate.source_label.clone(),
                coverage: candidate.coverage.clone(),
            });
            self.save_index();
        }

        Some(target_path)
    }

    /// Charge tous les candidats précédemment enregistrés dans le coffre pour une clé `<family>__<style>`.
    pub fn load_candidates_for(&self, registry_key: &str) -> Vec<EmbeddedFontCandidate> {
        let Some(metas) = self.index.entries.get(registry_key) else {
            return Vec::new();
        };

        let mut result = Vec::new();
        for meta in metas {
            let file_path =
                self.font_file_path(registry_key, &meta.stream_hash, &meta.extension);
            if !file_path.is_file() {
                continue;
            }
            result.push(EmbeddedFontCandidate {
                source_pdf: file_path.clone(),
                source_label: format!("{} (cache)", meta.source_label),
                stream_obj: None,
                cached_file: Some(file_path),
                extension: meta.extension.clone(),
                glyph_count: meta.glyph_count,
                is_complete: meta.is_complete,
                is_from_vault: true,
                coverage: meta.coverage.clone(),
                stream_hash: meta.stream_hash.clone(),
            });
        }
        result
    }

    pub fn total_stored_subsets(&self) -> usize {
        self.index.entries.values().map(Vec::len).sum()
    }

    pub fn clear_all(&mut self) -> Result<(), String> {
        self.index.entries.clear();
        if self.root_dir.exists() {
            std::fs::remove_dir_all(&self.root_dir).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn test_vault_roundtrip_and_dedup() {
        let tmp_dir = std::env::temp_dir().join("pdf_fonts_detector_vault_test");
        let _ = std::fs::remove_dir_all(&tmp_dir);

        let mut vault = SubsetVault::load_at(tmp_dir.clone());
        let data = b"FAKE_TTF_STREAM_BYTES_12345";
        let hash = hash_stream_bytes(data);
        let mut cps = BTreeSet::new();
        cps.insert('A' as u32);
        cps.insert('B' as u32);

        let cand = EmbeddedFontCandidate {
            source_pdf: PathBuf::from("doc1.pdf"),
            source_label: "doc1.pdf".to_string(),
            stream_obj: Some((10, 0)),
            cached_file: None,
            extension: "ttf".to_string(),
            glyph_count: 3,
            is_complete: false,
            is_from_vault: false,
            coverage: UnicodeCoverage::from_codepoints(cps),
            stream_hash: hash,
        };

        assert!(vault.store_candidate("roboto__bold", &cand, data).is_some());
        // Deuxième insertion identique : doit dédoublonner
        assert!(vault.store_candidate("roboto__bold", &cand, data).is_some());
        assert_eq!(vault.total_stored_subsets(), 1);

        // Rechargement depuis le disque
        let reloaded = SubsetVault::load_at(tmp_dir.clone());
        let loaded_cands = reloaded.load_candidates_for("roboto__bold");
        assert_eq!(loaded_cands.len(), 1);
        assert!(loaded_cands[0].is_from_vault);
        assert_eq!(loaded_cands[0].coverage.total_mapped(), 2);

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}

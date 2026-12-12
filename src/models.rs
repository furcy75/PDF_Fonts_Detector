//! Modèles de données agrégés multi-PDF pour PDF Fonts Detector.

use std::collections::BTreeSet;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallStatus {
    InstalledExact,
    InstalledFamily,
    Missing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    GoogleFonts,
    FontSquirrel,
    OpenSourceMirror,
    PdfEmbeddedComplete,
    PdfEmbeddedPartial,
    NotFound,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtractionMode {
    /// Police complète dans un PDF OU fusion de subsets couvrant l'alphabet complet.
    Full,
    /// Fusion de plusieurs subsets complémentaires (couverture élargie, encore partielle).
    MergedSubset,
    /// Extraction brute d'un seul sous-ensemble incomplet (avec suffixe `_subset`).
    Partial,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UnicodeCoverage {
    /// Ensemble des points de code Unicode mappés dans la table `cmap`.
    pub codepoints: BTreeSet<u32>,
    /// Nombre de lettres ASCII A-Z / a-z présentes (sur 52).
    pub basic_latin_letters: usize,
    /// Nombre de chiffres 0-9 présents (sur 10).
    pub digits: usize,
    /// Nombre de signes de ponctuation ASCII courants présents (sur 32).
    pub punctuation: usize,
}

impl UnicodeCoverage {
    pub fn from_codepoints(codepoints: BTreeSet<u32>) -> Self {
        let mut basic_latin_letters = 0usize;
        let mut digits = 0usize;
        let mut punctuation = 0usize;

        for &cp in &codepoints {
            if (b'A' as u32..=b'Z' as u32).contains(&cp)
                || (b'a' as u32..=b'z' as u32).contains(&cp)
            {
                basic_latin_letters += 1;
            } else if (b'0' as u32..=b'9' as u32).contains(&cp) {
                digits += 1;
            } else if (0x21..=0x2F).contains(&cp)
                || (0x3A..=0x40).contains(&cp)
                || (0x5B..=0x60).contains(&cp)
                || (0x7B..=0x7E).contains(&cp)
            {
                punctuation += 1;
            }
        }

        Self {
            codepoints,
            basic_latin_letters,
            digits,
            punctuation,
        }
    }

    pub fn total_mapped(&self) -> usize {
        self.codepoints.len()
    }

    /// Pourcentage de couverture sur le jeu ASCII imprimable de base (lettres + chiffres + ponctuation = 94).
    pub fn basic_ascii_percent(&self) -> u8 {
        let covered = self.basic_latin_letters + self.digits + self.punctuation;
        ((covered * 100) / 94).min(100) as u8
    }

    /// Considéré comme alphabet complet si quasi-totalité de A-Z/a-z (>= 50/52) et >= 80 caractères mappés.
    pub fn is_complete_alphabet(&self) -> bool {
        self.basic_latin_letters >= 50 && self.codepoints.len() >= 80
    }
}

#[derive(Debug, Clone)]
pub struct EmbeddedFontCandidate {
    /// PDF source (ou chemin du cache si issu du coffre persistant).
    pub source_pdf: PathBuf,
    /// Nom lisible de la source (nom du PDF ou label cache).
    pub source_label: String,
    /// Identifiant de l'objet PDF contenant le flux binaire (`/FontFile2` ou `/FontFile3`).
    pub stream_obj: Option<(u32, u16)>,
    /// Fichier binaire sauvegardé dans le coffre persistant de subsets.
    pub cached_file: Option<PathBuf>,
    /// Extension (`ttf` ou `otf`).
    pub extension: String,
    /// Nombre total de glyphes dans le flux binaire.
    pub glyph_count: u16,
    /// Indique si ce flux individuel est déjà complet (non sous-ensemble).
    pub is_complete: bool,
    /// Indique si ce candidat provient d'une session précédente (coffre persistant).
    pub is_from_vault: bool,
    /// Couverture Unicode calculée via `ttf-parser`.
    pub coverage: UnicodeCoverage,
    /// Empreinte hexadécimale du flux binaire pour dédoublonnage exact.
    pub stream_hash: String,
}

impl EmbeddedFontCandidate {
    pub fn is_truetype(&self) -> bool {
        self.extension.eq_ignore_ascii_case("ttf")
    }
}

#[derive(Debug, Clone)]
pub struct SystemFontInfo {
    pub file_path: PathBuf,
    pub family: String,
    pub subfamily: String,
    pub full_name: String,
    pub postscript_name: String,
    pub typographic_family: String,
    pub typographic_subfamily: String,
}

#[derive(Debug, Clone)]
pub struct CatalogMatch {
    pub source: SourceKind,
    pub catalog_family: String,
    pub download_id: String,
    pub preview_url: String,
    pub details: String,
}

/// Police agrégée et dédoublonnée à travers tous les PDF chargés + le coffre persistant de subsets.
#[derive(Debug, Clone)]
pub struct AggregatedFont {
    pub family_key: String,
    pub style_key: String,
    pub raw_name: String,
    pub clean_name: String,
    pub family: String,
    pub style: String,
    pub font_type: String,

    /// Liste dédoublonnée des PDF chargés contenant cette police.
    pub source_pdfs: Vec<PathBuf>,
    /// Pages de référence (cumulées).
    pub pages: Vec<u32>,
    /// Tous les flux embarqués exploitables (.ttf / .otf) trouvés dans les PDF ou dans le coffre persistant.
    pub candidates: Vec<EmbeddedFontCandidate>,
    /// Union de tous les points de code Unicode couverts par les candidats disponibles.
    pub merged_coverage: UnicodeCoverage,
    /// Indique si au moins un PDF embarque cette police (même dans un format non-TTF comme Type1 PFB).
    pub has_any_embedded_stream: bool,

    // État enrichi après comparaison système & recherche en ligne
    pub install_status: InstallStatus,
    pub matched_system_font: Option<SystemFontInfo>,
    pub catalog_match: Option<CatalogMatch>,
    pub downloaded_files: Vec<PathBuf>,
    pub selected: bool,
}

impl AggregatedFont {
    pub fn registry_key(&self) -> String {
        format!("{}__{}", self.family_key, self.style_key)
    }

    pub fn display_name(&self) -> String {
        if !self.style.is_empty() && !self.style.eq_ignore_ascii_case("regular") {
            format!("{} {}", self.family, self.style)
        } else {
            self.family.clone()
        }
    }

    pub fn recompute_merged_coverage(&mut self) {
        let mut union = BTreeSet::new();
        for cand in &self.candidates {
            union.extend(cand.coverage.codepoints.iter().copied());
        }
        self.merged_coverage = UnicodeCoverage::from_codepoints(union);
    }

    pub fn best_single_candidate(&self) -> Option<&EmbeddedFontCandidate> {
        self.candidates.iter().max_by_key(|c| {
            (
                c.is_complete,
                c.coverage.total_mapped(),
                c.glyph_count as usize,
                !c.is_from_vault,
            )
        })
    }

    pub fn truetype_candidates(&self) -> Vec<&EmbeddedFontCandidate> {
        self.candidates.iter().filter(|c| c.is_truetype()).collect()
    }

    pub fn vault_candidate_count(&self) -> usize {
        self.candidates.iter().filter(|c| c.is_from_vault).count()
    }

    pub fn pdf_candidate_count(&self) -> usize {
        self.candidates.iter().filter(|c| !c.is_from_vault).count()
    }

    pub fn has_complete_single_candidate(&self) -> bool {
        self.candidates.iter().any(|c| c.is_complete)
    }

    /// Vrai si au moins 2 subsets TrueType apportent ensemble davantage de caractères que le meilleur seul.
    pub fn can_merge_truetype_subsets(&self) -> bool {
        let tt = self.truetype_candidates();
        if tt.len() < 2 {
            return false;
        }
        let max_single = tt
            .iter()
            .map(|c| c.coverage.total_mapped())
            .max()
            .unwrap_or(0);
        let mut tt_union = BTreeSet::new();
        for c in &tt {
            tt_union.extend(c.coverage.codepoints.iter().copied());
        }
        tt_union.len() > max_single
    }

    /// Détermine le meilleur mode d'extraction possible à partir des PDF chargés et du coffre de subsets.
    pub fn extraction_mode(&self) -> Option<ExtractionMode> {
        if self.candidates.is_empty() {
            return None;
        }
        if self.has_complete_single_candidate() {
            return Some(ExtractionMode::Full);
        }
        if self.can_merge_truetype_subsets() {
            // Vérifier si la fusion des subsets TrueType couvre désormais l'alphabet complet
            let mut tt_union = BTreeSet::new();
            for c in self.truetype_candidates() {
                tt_union.extend(c.coverage.codepoints.iter().copied());
            }
            let merged_tt = UnicodeCoverage::from_codepoints(tt_union);
            if merged_tt.is_complete_alphabet() {
                return Some(ExtractionMode::Full);
            }
            return Some(ExtractionMode::MergedSubset);
        }
        Some(ExtractionMode::Partial)
    }

    pub fn can_download_online(&self) -> bool {
        matches!(
            self.catalog_match.as_ref().map(|m| m.source),
            Some(SourceKind::GoogleFonts | SourceKind::FontSquirrel | SourceKind::OpenSourceMirror)
        )
    }

    pub fn can_extract_from_pdf(&self) -> bool {
        self.extraction_mode().is_some()
    }

    pub fn is_recoverable(&self) -> bool {
        self.install_status != InstallStatus::InstalledExact
            && (self.can_download_online() || self.can_extract_from_pdf())
    }

    /// Nombre effectif de glyphes/caractères qui seront obtenus par extraction ou fusion.
    pub fn effective_glyph_count(&self) -> usize {
        if let Some(best) = self.best_single_candidate() {
            if best.is_complete {
                return best.glyph_count as usize;
            }
            if self.can_merge_truetype_subsets() {
                return self
                    .merged_coverage
                    .total_mapped()
                    .max(best.glyph_count as usize);
            }
            return best.glyph_count as usize;
        }
        0
    }

    pub fn pages_summary(&self) -> String {
        if self.pages.is_empty() {
            return "-".to_string();
        }
        let mut sorted = self.pages.clone();
        sorted.sort_unstable();
        sorted.dedup();
        if sorted.len() <= 5 {
            return sorted
                .iter()
                .map(|p| p.to_string())
                .collect::<Vec<_>>()
                .join(", ");
        }

        let mut ranges = Vec::new();
        let mut start = sorted[0];
        let mut prev = sorted[0];
        for &p in &sorted[1..] {
            if p == prev + 1 {
                prev = p;
            } else {
                ranges.push(if start == prev {
                    start.to_string()
                } else {
                    format!("{start}-{prev}")
                });
                start = p;
                prev = p;
            }
        }
        ranges.push(if start == prev {
            start.to_string()
        } else {
            format!("{start}-{prev}")
        });

        let summary = ranges.join(", ");
        if summary.len() > 24 {
            format!(
                "{} p. ({}–{})",
                sorted.len(),
                sorted[0],
                sorted[sorted.len() - 1]
            )
        } else {
            summary
        }
    }
}

/// Alias de compatibilité interne pour les modules existants.
pub type PdfFontInfo = AggregatedFont;

#[derive(Debug, Clone, Default)]
pub struct GlobalFontRegistry {
    pub pdf_paths: Vec<PathBuf>,
    pub total_pages: usize,
    pub fonts: Vec<AggregatedFont>,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct FontActionResult {
    pub font_name: String,
    pub success: bool,
    pub message: String,
    pub files: Vec<PathBuf>,
}

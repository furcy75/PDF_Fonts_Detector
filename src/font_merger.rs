//! Fusion réelle de sous-ensembles TrueType (tables glyf, loca, hmtx, cmap, head, hhea, maxp, post)
//! via les crates Google Fontations (`write-fonts` / `read-fonts`).

use std::collections::{BTreeMap, HashMap};

use write_fonts::from_obj::{FromObjRef, ToOwnedTable};
use write_fonts::read::tables::glyf::Glyf as ReadGlyf;
use write_fonts::read::tables::hmtx::Hmtx as ReadHmtx;
use write_fonts::read::tables::loca::Loca as ReadLoca;
use write_fonts::read::types::GlyphId;
use write_fonts::read::{FontData, FontRef, TableProvider};
use write_fonts::tables::cmap::Cmap;
use write_fonts::tables::glyf::{GlyfLocaBuilder, Glyph};
use write_fonts::tables::head::Head;
use write_fonts::tables::hhea::Hhea;
use write_fonts::tables::hmtx::{Hmtx, LongMetric};
use write_fonts::tables::loca::LocaFormat;
use write_fonts::tables::maxp::Maxp;
use write_fonts::tables::post::Post;
use write_fonts::FontBuilder;

#[derive(Debug, Clone)]
pub struct MergedFontOutput {
    pub bytes: Vec<u8>,
    pub total_glyphs: u16,
    pub total_codepoints: usize,
    pub added_glyphs: usize,
    pub merged_sources: usize,
}

/// Extrait la table `(char -> GlyphId)` d'une police via `ttf-parser` (fiable pour tous les formats cmap).
fn extract_char_map(bytes: &[u8]) -> Result<BTreeMap<char, u16>, String> {
    let face = ttf_parser::Face::parse(bytes, 0).map_err(|e| format!("ttf-parser: {e}"))?;
    let mut map = BTreeMap::new();
    if let Some(cmap) = face.tables().cmap {
        for subtable in cmap.subtables {
            if subtable.is_unicode() {
                subtable.codepoints(|cp| {
                    if let Some(ch) = char::from_u32(cp) {
                        if let Some(gid) = subtable.glyph_index(cp) {
                            if gid.0 != 0 {
                                map.entry(ch).or_insert(gid.0);
                            }
                        }
                    }
                });
            }
        }
    }
    Ok(map)
}

/// Importe un glyphe (simple, vide ou composite) depuis `donor` dans `merged_glyphs` + `merged_metrics`,
/// en copiant et remappant récursivement tous les composants des glyphes composites.
#[allow(clippy::too_many_arguments)]
fn import_donor_glyph(
    donor_gid: u16,
    donor_loca: &ReadLoca<'_>,
    donor_glyf: &ReadGlyf<'_>,
    donor_hmtx: &ReadHmtx<'_>,
    merged_glyphs: &mut Vec<Glyph>,
    merged_metrics: &mut Vec<LongMetric>,
    gid_map: &mut HashMap<u16, u16>,
    visiting: &mut Vec<u16>,
) -> Result<u16, String> {
    if let Some(&existing) = gid_map.get(&donor_gid) {
        return Ok(existing);
    }
    if visiting.contains(&donor_gid) {
        // Garde-fou contre une référence circulaire malformée dans un PDF
        return Ok(0);
    }
    if merged_glyphs.len() >= (u16::MAX as usize - 1) {
        return Err("Limite maximale de 65534 glyphes atteinte lors de la fusion.".to_string());
    }

    visiting.push(donor_gid);

    let read_gid = GlyphId::new(donor_gid as u32);
    let mut owned_glyph = match donor_loca.get_glyf(read_gid, donor_glyf) {
        Ok(Some(rg)) => Glyph::from_obj_ref(&rg, FontData::new(&[])),
        Ok(None) => Glyph::Empty,
        Err(_) => Glyph::Empty,
    };

    // Si c'est un glyphe composite, importer d'abord ses composants et remapper leurs GlyphId !
    if let Glyph::Composite(ref mut comp) = owned_glyph {
        let orig_components: Vec<u16> = comp
            .components()
            .iter()
            .map(|c| c.glyph.to_u32() as u16)
            .collect();
        let mut new_gids = Vec::with_capacity(orig_components.len());
        for comp_gid in orig_components {
            let mapped = import_donor_glyph(
                comp_gid,
                donor_loca,
                donor_glyf,
                donor_hmtx,
                merged_glyphs,
                merged_metrics,
                gid_map,
                visiting,
            )?;
            new_gids.push(mapped);
        }
        for (component, new_gid) in comp.components_mut().iter_mut().zip(new_gids) {
            component.glyph = GlyphId::new(new_gid as u32);
        }
    }

    let advance = donor_hmtx.advance(read_gid).unwrap_or(500);
    let lsb = donor_hmtx.side_bearing(read_gid).unwrap_or(0);

    let new_gid = merged_glyphs.len() as u16;
    merged_glyphs.push(owned_glyph);
    merged_metrics.push(LongMetric::new(advance, lsb));
    gid_map.insert(donor_gid, new_gid);

    visiting.pop();
    Ok(new_gid)
}

/// Fusionne 2+ sous-ensembles TrueType (`.ttf` contenant `glyf` + `loca`) en une seule police TrueType valide.
pub fn merge_truetype_subsets(font_binaries: &[Vec<u8>]) -> Result<MergedFontOutput, String> {
    if font_binaries.len() < 2 {
        return Err("Au moins deux sous-ensembles TrueType sont nécessaires pour fusionner.".to_string());
    }

    // Trier les candidats du plus riche au moins riche (le plus riche sert de police de base)
    let mut ranked: Vec<(usize, &Vec<u8>, BTreeMap<char, u16>)> = Vec::new();
    for bin in font_binaries {
        // Ne retenir que les vraies polices TrueType (glyf + loca)
        let Ok(fref) = FontRef::new(bin) else {
            continue;
        };
        if fref.glyf().is_err() || fref.loca(None).is_err() || fref.hmtx().is_err() {
            continue;
        }
        if let Ok(cmap) = extract_char_map(bin) {
            ranked.push((cmap.len(), bin, cmap));
        }
    }

    if ranked.len() < 2 {
        return Err(
            "Moins de deux polices TrueType (glyf/loca) exploitables pour la fusion.".to_string(),
        );
    }

    ranked.sort_by(|a, b| b.0.cmp(&a.0));

    let base_bytes = ranked[0].1;
    let base_cmap = &ranked[0].2;
    let base_ref = FontRef::new(base_bytes).map_err(|e| format!("Base FontRef: {e}"))?;

    let base_glyf = base_ref.glyf().map_err(|e| format!("Base glyf: {e}"))?;
    let base_loca = base_ref.loca(None).map_err(|e| format!("Base loca: {e}"))?;
    let base_hmtx = base_ref.hmtx().map_err(|e| format!("Base hmtx: {e}"))?;
    let mut head: Head = base_ref
        .head()
        .map_err(|e| format!("Base head: {e}"))?
        .to_owned_table();
    let mut hhea: Hhea = base_ref
        .hhea()
        .map_err(|e| format!("Base hhea: {e}"))?
        .to_owned_table();
    let mut maxp: Maxp = base_ref
        .maxp()
        .map_err(|e| format!("Base maxp: {e}"))?
        .to_owned_table();

    let base_num_glyphs = maxp.num_glyphs;
    let mut merged_glyphs: Vec<Glyph> = Vec::with_capacity(base_num_glyphs as usize + 128);
    let mut merged_metrics: Vec<LongMetric> = Vec::with_capacity(base_num_glyphs as usize + 128);

    // 1. Copier intégralement tous les glyphes de la base en conservant leurs GIDs d'origine
    for gid in 0..base_num_glyphs {
        let rgid = GlyphId::new(gid as u32);
        let glyph = match base_loca.get_glyf(rgid, &base_glyf) {
            Ok(Some(rg)) => Glyph::from_obj_ref(&rg, FontData::new(&[])),
            _ => Glyph::Empty,
        };
        let adv = base_hmtx.advance(rgid).unwrap_or(500);
        let lsb = base_hmtx.side_bearing(rgid).unwrap_or(0);
        merged_glyphs.push(glyph);
        merged_metrics.push(LongMetric::new(adv, lsb));
    }

    let mut merged_cmap: BTreeMap<char, GlyphId> = BTreeMap::new();
    for (&ch, &gid) in base_cmap {
        if gid < base_num_glyphs {
            merged_cmap.insert(ch, GlyphId::new(gid as u32));
        }
    }

    // 2. Fusionner chaque police donneuse
    let mut merged_sources = 1usize;
    let mut total_added_glyphs = 0usize;

    for &(_, donor_bytes, ref donor_cmap) in &ranked[1..] {
        let Ok(donor_ref) = FontRef::new(donor_bytes) else {
            continue;
        };
        let (Ok(donor_glyf), Ok(donor_loca), Ok(donor_hmtx)) =
            (donor_ref.glyf(), donor_ref.loca(None), donor_ref.hmtx())
        else {
            continue;
        };

        // Mettre à jour les bornes maxp si la donneuse a des glyphes plus complexes
        if let Ok(d_maxp) = donor_ref.maxp() {
            if let (Some(bm), Some(dm)) = (maxp.max_points.as_mut(), d_maxp.max_points()) {
                *bm = (*bm).max(dm);
            }
            if let (Some(bm), Some(dm)) = (maxp.max_contours.as_mut(), d_maxp.max_contours()) {
                *bm = (*bm).max(dm);
            }
            if let (Some(bm), Some(dm)) = (
                maxp.max_composite_points.as_mut(),
                d_maxp.max_composite_points(),
            ) {
                *bm = (*bm).max(dm);
            }
            if let (Some(bm), Some(dm)) = (
                maxp.max_composite_contours.as_mut(),
                d_maxp.max_composite_contours(),
            ) {
                *bm = (*bm).max(dm);
            }
            if let (Some(bm), Some(dm)) = (
                maxp.max_component_elements.as_mut(),
                d_maxp.max_component_elements(),
            ) {
                *bm = (*bm).max(dm);
            }
            if let (Some(bm), Some(dm)) = (
                maxp.max_component_depth.as_mut(),
                d_maxp.max_component_depth(),
            ) {
                *bm = (*bm).max(dm);
            }
        }

        let mut gid_map: HashMap<u16, u16> = HashMap::new();
        let mut visiting: Vec<u16> = Vec::new();
        let before_count = merged_glyphs.len();
        let mut donor_contributed = false;

        for (&ch, &donor_gid) in donor_cmap {
            if merged_cmap.contains_key(&ch) {
                continue;
            }
            if let Ok(new_gid) = import_donor_glyph(
                donor_gid,
                &donor_loca,
                &donor_glyf,
                &donor_hmtx,
                &mut merged_glyphs,
                &mut merged_metrics,
                &mut gid_map,
                &mut visiting,
            ) {
                merged_cmap.insert(ch, GlyphId::new(new_gid as u32));
                donor_contributed = true;
            }
        }

        if donor_contributed {
            merged_sources += 1;
            total_added_glyphs += merged_glyphs.len().saturating_sub(before_count);
        }
    }

    // 3. Reconstruire glyf + loca via GlyfLocaBuilder
    let mut glyf_loca_builder = GlyfLocaBuilder::new();
    for glyph in &merged_glyphs {
        glyf_loca_builder
            .add_glyph(glyph)
            .map_err(|e| format!("GlyfLocaBuilder: {e}"))?;
    }
    let (glyf_table, loca_table, loca_format) = glyf_loca_builder.build();

    let total_glyphs = merged_glyphs.len() as u16;
    head.index_to_loc_format = match loca_format {
        LocaFormat::Short => 0,
        LocaFormat::Long => 1,
    };
    hhea.number_of_h_metrics = total_glyphs;
    maxp.num_glyphs = total_glyphs;

    let hmtx_table = Hmtx::new(merged_metrics, Vec::new());
    let cmap_table = Cmap::from_mappings(merged_cmap.iter().map(|(&c, &g)| (c, g)))
        .map_err(|e| format!("Cmap::from_mappings: {e:?}"))?;

    // Table post version 3.0 propre (évite toute incohérence de noms de glyphes après fusion)
    let post_table = if let Ok(bp) = base_ref.post() {
        Post::new(
            bp.italic_angle(),
            bp.underline_position(),
            bp.underline_thickness(),
            bp.is_fixed_pitch(),
            bp.min_mem_type42(),
            bp.max_mem_type42(),
            bp.min_mem_type1(),
            bp.max_mem_type1(),
        )
    } else {
        Post::default()
    };

    // 4. Assembler la police finale
    let mut builder = FontBuilder::new();
    builder
        .add_table(&head)
        .map_err(|e| format!("add head: {e}"))?;
    builder
        .add_table(&hhea)
        .map_err(|e| format!("add hhea: {e}"))?;
    builder
        .add_table(&maxp)
        .map_err(|e| format!("add maxp: {e}"))?;
    builder
        .add_table(&hmtx_table)
        .map_err(|e| format!("add hmtx: {e}"))?;
    builder
        .add_table(&cmap_table)
        .map_err(|e| format!("add cmap: {e}"))?;
    builder
        .add_table(&glyf_table)
        .map_err(|e| format!("add glyf: {e}"))?;
    builder
        .add_table(&loca_table)
        .map_err(|e| format!("add loca: {e}"))?;
    builder
        .add_table(&post_table)
        .map_err(|e| format!("add post: {e}"))?;
    builder.copy_missing_tables(base_ref);

    let out_bytes = builder.build();

    // Validation finale avec ttf-parser
    ttf_parser::Face::parse(&out_bytes, 0)
        .map_err(|e| format!("La police fusionnée est invalide ({e})"))?;

    Ok(MergedFontOutput {
        bytes: out_bytes,
        total_glyphs,
        total_codepoints: merged_cmap.len(),
        added_glyphs: total_added_glyphs,
        merged_sources,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Construit un mini fichier TrueType synthétique valide contenant uniquement les caractères `chars`.
    fn build_synthetic_subset_ttf(chars: &[char]) -> Vec<u8> {
        let mut glyf_builder = GlyfLocaBuilder::new();
        // GID 0 : .notdef (vide)
        glyf_builder.add_glyph(&Glyph::Empty).unwrap();
        let mut metrics = vec![LongMetric::new(500, 0)];
        let mut mappings: Vec<(char, GlyphId)> = Vec::new();

        for (i, &ch) in chars.iter().enumerate() {
            glyf_builder.add_glyph(&Glyph::Empty).unwrap();
            metrics.push(LongMetric::new(600, 20));
            mappings.push((ch, GlyphId::new((i + 1) as u32)));
        }

        let (glyf, loca, fmt) = glyf_builder.build();
        let num_glyphs = metrics.len() as u16;

        let mut head = Head::default();
        head.units_per_em = 1000;
        head.index_to_loc_format = match fmt {
            LocaFormat::Short => 0,
            LocaFormat::Long => 1,
        };

        let mut hhea = Hhea::default();
        hhea.number_of_h_metrics = num_glyphs;

        let mut maxp = Maxp::default();
        maxp.num_glyphs = num_glyphs;

        let hmtx = Hmtx::new(metrics, Vec::new());
        let cmap = Cmap::from_mappings(mappings).unwrap();
        let post = Post::default();

        let mut fb = FontBuilder::new();
        fb.add_table(&head).unwrap();
        fb.add_table(&hhea).unwrap();
        fb.add_table(&maxp).unwrap();
        fb.add_table(&hmtx).unwrap();
        fb.add_table(&cmap).unwrap();
        fb.add_table(&glyf).unwrap();
        fb.add_table(&loca).unwrap();
        fb.add_table(&post).unwrap();
        fb.build()
    }

    #[test]
    fn test_merge_two_complementary_truetype_subsets() {
        let subset_a: Vec<char> = ('A'..='M').collect();
        let subset_b: Vec<char> = ('N'..='Z').collect();

        let ttf_a = build_synthetic_subset_ttf(&subset_a);
        let ttf_b = build_synthetic_subset_ttf(&subset_b);

        let merged = merge_truetype_subsets(&[ttf_a, ttf_b]).expect("merge should succeed");
        assert_eq!(merged.merged_sources, 2);
        assert_eq!(merged.total_codepoints, 26);
        assert_eq!(merged.added_glyphs, 13);

        let face = ttf_parser::Face::parse(&merged.bytes, 0).expect("valid merged ttf");
        for ch in 'A'..='Z' {
            assert!(
                face.glyph_index(ch).is_some(),
                "Merged font should contain glyph for '{ch}'"
            );
        }
    }
}

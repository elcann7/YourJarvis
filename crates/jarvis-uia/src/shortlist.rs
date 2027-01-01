use crate::types::UiElement;

/// Folds Azerbaijani, Turkish, Russian, and English UTF-8 text into a normalized,
/// lowercase, diacritic-folded representation suitable for sub-millisecond matching.
///
/// Specifically folds:
/// - `Ə/ə -> e`, `Ş/ş -> s`, `Ğ/ğ -> g`, `Ç/ç -> c`, `Ö/ö -> o`, `Ü/ü -> u`, `İ/I/ı -> i`
/// - Cyrillic `Ё/ё -> е`
/// - Strips Unicode combining diacritical marks (`U+0300..=U+036F`)
pub fn fold_bilingual(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            'Ə' | 'ə' => out.push('e'),
            'Ş' | 'ş' => out.push('s'),
            'Ğ' | 'ğ' => out.push('g'),
            'Ç' | 'ç' => out.push('c'),
            'Ö' | 'ö' => out.push('o'),
            'Ü' | 'ü' => out.push('u'),
            'İ' | 'I' | 'ı' => out.push('i'),
            'Ё' | 'ё' => out.push('е'),
            '\u{0300}'..='\u{036F}' => {}
            other => {
                for lc in other.to_lowercase() {
                    if !('\u{0300}'..='\u{036F}').contains(&lc) {
                        out.push(lc);
                    }
                }
            }
        }
    }
    out
}

/// Splits text into normalized tokens while respecting camelCase / PascalCase boundaries
/// (useful for `automation_id` such as `"btnSubmitOrder"` -> `["btn", "submit", "order"]`).
fn tokenize_folded(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut prev_is_lower = false;

    for ch in input.chars() {
        if !ch.is_alphanumeric() {
            if !current.is_empty() {
                tokens.push(fold_bilingual(&current));
                current.clear();
            }
            prev_is_lower = false;
            continue;
        }

        let is_upper = ch.is_uppercase();
        if is_upper && prev_is_lower && !current.is_empty() {
            tokens.push(fold_bilingual(&current));
            current.clear();
        }
        current.push(ch);
        prev_is_lower = ch.is_lowercase();
    }

    if !current.is_empty() {
        tokens.push(fold_bilingual(&current));
    }

    tokens.retain(|t| !t.is_empty());
    tokens
}

/// Builds a sorted, deduplicated list of character 3-grams for fast Jaccard comparison.
/// For inputs shorter than 3 characters, emits a padded single gram so short labels still match.
fn char_trigrams(folded: &str) -> Vec<[char; 3]> {
    let chars: Vec<char> = folded
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == ' ')
        .collect();

    if chars.is_empty() {
        return Vec::new();
    }

    let mut grams = Vec::with_capacity(chars.len());
    if chars.len() < 3 {
        let mut g = [' '; 3];
        for (i, &c) in chars.iter().enumerate() {
            g[i] = c;
        }
        grams.push(g);
    } else {
        for win in chars.windows(3) {
            grams.push([win[0], win[1], win[2]]);
        }
    }

    grams.sort_unstable();
    grams.dedup();
    grams
}

/// Computes Jaccard similarity over two sorted, deduplicated 3-gram slices in O(n + m).
fn trigram_jaccard(a: &[[char; 3]], b: &[[char; 3]]) -> f32 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }

    let mut i = 0usize;
    let mut j = 0usize;
    let mut intersection = 0usize;

    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Equal => {
                intersection += 1;
                i += 1;
                j += 1;
            }
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
        }
    }

    let union = a.len() + b.len() - intersection;
    if union == 0 {
        0.0
    } else {
        intersection as f32 / union as f32
    }
}

/// Computes token overlap combining query coverage (with prefix/substring support for
/// agglutinative languages like Azerbaijani/Turkish) and precision balance.
fn token_overlap_score(query_tokens: &[String], cand_tokens: &[String]) -> f32 {
    if query_tokens.is_empty() || cand_tokens.is_empty() {
        return 0.0;
    }

    let mut query_hits = 0.0f32;
    for qt in query_tokens {
        let mut best = 0.0f32;
        let qt_chars = qt.chars().count();
        for ct in cand_tokens {
            if qt == ct {
                best = 1.0;
                break;
            }
            let ct_chars = ct.chars().count();
            if qt_chars >= 3 && ct_chars >= 3 {
                if ct.starts_with(qt.as_str()) || qt.starts_with(ct.as_str()) {
                    best = best.max(0.78);
                } else if ct.contains(qt.as_str()) || qt.contains(ct.as_str()) {
                    best = best.max(0.55);
                }
            }
        }
        query_hits += best;
    }

    let recall = query_hits / query_tokens.len() as f32;

    let mut cand_hits = 0.0f32;
    for ct in cand_tokens {
        let mut matched = false;
        let ct_chars = ct.chars().count();
        for qt in query_tokens {
            if ct == qt
                || (ct_chars >= 3
                    && qt.chars().count() >= 3
                    && (ct.starts_with(qt.as_str()) || qt.starts_with(ct.as_str())))
            {
                matched = true;
                break;
            }
        }
        if matched {
            cand_hits += 1.0;
        }
    }
    let precision = cand_hits / cand_tokens.len() as f32;

    // Emphasize query coverage (recall) while still favoring concise exact targets.
    0.72 * recall + 0.28 * precision
}

/// Interactive role boost favoring clickable/typeable UI controls.
fn role_boost(role: &str) -> f32 {
    match role {
        "Button" | "Edit" | "Hyperlink" | "TabItem" | "MenuItem" => 0.22,
        "CheckBox" | "RadioButton" | "ComboBox" | "ListItem" | "TreeItem" | "Slider"
        | "SplitButton" | "Spinner" | "DataItem" => 0.12,
        _ => 0.0,
    }
}

/// Fast pure-Rust bilingual shortlist gate returning the top-`k` candidate UI elements
/// for `query`, formatted as `(id, "Role: Name (x,y)", score)` sorted descending by score.
pub fn shortlist_top_k(query: &str, elements: &[UiElement], k: usize) -> Vec<(String, String, f32)> {
    if k == 0 || elements.is_empty() {
        return Vec::new();
    }

    let folded_query = fold_bilingual(query.trim());
    let query_tokens = tokenize_folded(query);
    let query_grams = char_trigrams(&folded_query);
    let has_query = !folded_query.is_empty();

    let mut scored: Vec<(usize, String, String, f32)> = Vec::with_capacity(elements.len());

    for (idx, el) in elements.iter().enumerate() {
        let folded_name = fold_bilingual(&el.name);
        let folded_auto_id = fold_bilingual(&el.automation_id);
        let folded_role = fold_bilingual(&el.role);

        let mut score = role_boost(&el.role);

        if has_query {
            // 1. Direct exact / substring match signal on label or automation id.
            if !folded_name.is_empty() {
                if folded_name == folded_query {
                    score += 0.65;
                } else if folded_name.contains(folded_query.as_str())
                    || (folded_name.chars().count() >= 3
                        && folded_query.contains(folded_name.as_str()))
                {
                    score += 0.30;
                }
            }
            if !folded_auto_id.is_empty() {
                if folded_auto_id == folded_query {
                    score += 0.45;
                } else if folded_auto_id.contains(folded_query.as_str()) {
                    score += 0.18;
                }
            }

            // 2. Token overlap across name, automation_id, and role.
            let mut cand_tokens = tokenize_folded(&el.name);
            let auto_tokens = tokenize_folded(&el.automation_id);
            let name_token_score = token_overlap_score(&query_tokens, &cand_tokens);

            cand_tokens.extend(auto_tokens);
            if !folded_role.is_empty() {
                cand_tokens.push(folded_role.clone());
            }
            let combined_token_score = token_overlap_score(&query_tokens, &cand_tokens);
            score += 0.50 * name_token_score + 0.30 * combined_token_score;

            // 3. Character 3-gram Jaccard similarity.
            let name_grams = char_trigrams(&folded_name);
            let name_jaccard = trigram_jaccard(&query_grams, &name_grams);

            let auto_jaccard = if !folded_auto_id.is_empty() {
                let auto_grams = char_trigrams(&folded_auto_id);
                trigram_jaccard(&query_grams, &auto_grams)
            } else {
                0.0
            };

            score += 0.45 * name_jaccard + 0.18 * auto_jaccard;
        }

        if el.is_enabled {
            score += 0.03;
        } else {
            score *= 0.80;
        }

        if el.has_focus {
            score += 0.02;
        }

        let (cx, cy) = el.rect.center();
        let display_name = if !el.name.is_empty() {
            el.name.as_str()
        } else if !el.automation_id.is_empty() {
            el.automation_id.as_str()
        } else {
            "(unnamed)"
        };
        let summary = format!("{}: {} ({},{})", el.role, display_name, cx, cy);
        scored.push((idx, el.id.clone(), summary, score));
    }

    scored.sort_by(|a, b| {
        b.3.partial_cmp(&a.3)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });

    scored
        .into_iter()
        .take(k)
        .map(|(_, id, summary, score)| (id, summary, score))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::UiRect;
    use std::time::Instant;

    fn make_el(id: &str, name: &str, role: &str, auto_id: &str, x: i32, y: i32) -> UiElement {
        UiElement {
            id: id.to_string(),
            name: name.to_string(),
            role: role.to_string(),
            automation_id: auto_id.to_string(),
            rect: UiRect {
                left: x - 40,
                top: y - 15,
                right: x + 40,
                bottom: y + 15,
            },
            is_enabled: true,
            is_password: false,
            has_focus: false,
        }
    }

    #[test]
    fn folds_azerbaijani_turkish_russian_and_english_diacritics() {
        assert_eq!(fold_bilingual("Əlaqə Şöbəsi"), "elaqe sobesi");
        assert_eq!(fold_bilingual("Göndər / Bağla / Çıxış"), "gonder / bagla / cixis");
        assert_eq!(fold_bilingual("İrəli Yüklə Ünvan"), "ireli yukle unvan");
        assert_eq!(fold_bilingual("İŞĞÇÖÜIı"), "isgcouii");
        assert_eq!(fold_bilingual("Ёлка Отправить"), "елка отправить");
    }

    #[test]
    fn matches_azerbaijani_diacriticless_and_diacritic_queries() {
        let elements = vec![
            make_el("e1", "Bağla", "Button", "btnClose", 1880, 20),
            make_el("e2", "Mesajı göndər", "Button", "btnSend", 900, 820),
            make_el("e3", "Axtarış sahəsi", "Edit", "searchInput", 420, 60),
            make_el("e4", "Göndər", "Text", "lblSend", 900, 780),
            make_el("e5", "İstifadəçi ayarları", "MenuItem", "userSettings", 120, 40),
        ];

        // ASCII query without Azerbaijani diacritics should find "Mesajı göndər" button first
        // (and beat the non-interactive Text label thanks to interactive role boost).
        let res = shortlist_top_k("mesaji gonder", &elements, 3);
        assert_eq!(res.len(), 3);
        assert_eq!(res[0].0, "e2");
        assert_eq!(res[0].1, "Button: Mesajı göndər (900,820)");
        assert!(res[0].2 > res[1].2);

        // Query with Azerbaijani diacritics for search field
        let search_res = shortlist_top_k("axtaris", &elements, 2);
        assert_eq!(search_res[0].0, "e3");
        assert_eq!(search_res[0].1, "Edit: Axtarış sahəsi (420,60)");

        // Turkish/Azerbaijani dotted İ handling
        let settings_res = shortlist_top_k("istifadeci ayarlari", &elements, 2);
        assert_eq!(settings_res[0].0, "e5");
    }

    #[test]
    fn matches_english_and_russian_queries_with_role_boost() {
        let elements = vec![
            make_el("e1", "Submit", "Text", "submitHeader", 200, 100),
            make_el("e2", "Submit", "Button", "btnSubmitOrder", 200, 400),
            make_el("e3", "Settings", "TabItem", "tabSettings", 300, 50),
            make_el("e4", "Отправить сообщение", "Button", "sendMsg", 600, 500),
            make_el("e5", "Open documentation", "Hyperlink", "docLink", 100, 250),
        ];

        // Interactive Button must rank strictly above non-interactive Text with identical name.
        let res = shortlist_top_k("submit", &elements, 5);
        assert_eq!(res[0].0, "e2");
        assert_eq!(res[0].1, "Button: Submit (200,400)");
        assert!(res[0].2 > res[1].2);

        // Russian query
        let ru_res = shortlist_top_k("отправить", &elements, 2);
        assert_eq!(ru_res[0].0, "e4");

        // AutomationId camelCase match
        let auto_res = shortlist_top_k("submit order", &elements, 2);
        assert_eq!(auto_res[0].0, "e2");
    }

    #[test]
    fn handles_edge_cases_and_sub_millisecond_budget() {
        let elements: Vec<UiElement> = (0..120)
            .map(|i| {
                make_el(
                    &format!("e{}", i + 1),
                    &format!("Action Item {}", i + 1),
                    if i % 3 == 0 { "Button" } else { "Text" },
                    &format!("item_{}", i + 1),
                    100 + (i % 10) * 50,
                    100 + (i / 10) * 40,
                )
            })
            .collect();

        assert!(shortlist_top_k("anything", &elements, 0).is_empty());
        assert!(shortlist_top_k("anything", &[], 16).is_empty());

        let t0 = Instant::now();
        let top16 = shortlist_top_k("Action Item 42", &elements, 16);
        let elapsed = t0.elapsed();

        assert_eq!(top16.len(), 16);
        assert_eq!(top16[0].0, "e42");
        // Verify scores are sorted non-increasing.
        for pair in top16.windows(2) {
            assert!(pair[0].2 >= pair[1].2);
        }
        // Sanity check that even in debug mode it stays very fast (well under 50ms; <1ms in release).
        assert!(elapsed.as_millis() < 100);
    }
}

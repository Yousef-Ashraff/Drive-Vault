use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use strsim::normalized_levenshtein;
use walkdir::WalkDir;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchSuggestion {
    pub name: String,
    pub item_type: String, // "folder" | "file"
    pub relative_path: String,
    pub parent_folder: String,
    pub extension: String,
    pub size_bytes: u64,
    pub file_count: usize,
    pub score: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecentSearchEntry {
    pub query: String,
    pub item_type: Option<String>,
    pub relative_path: Option<String>,
    pub timestamp: String,
}

pub fn normalize_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_space = true;

    for ch in input.trim().chars() {
        // Strip Arabic tashkeel (diacritics) and tatweel
        let code = ch as u32;
        if (0x064B..=0x065F).contains(&code) || code == 0x0670 || code == 0x0640 {
            continue;
        }

        let mapped = match ch {
            'أ' | 'إ' | 'آ' | 'ٱ' => 'ا',
            'ة' => 'ه',
            'ى' | 'ئ' => 'ي',
            'ؤ' => 'و',
            c => c,
        };

        let is_arabic = (0x0600..=0x06FF).contains(&(mapped as u32));
        if mapped.is_alphanumeric() || is_arabic {
            for lc in mapped.to_lowercase() {
                out.push(lc);
            }
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }

    out.trim().to_string()
}

fn score_target(norm_query: &str, target: &str) -> f64 {
    if norm_query.is_empty() || target.is_empty() {
        return 0.0;
    }
    if norm_query == target {
        return 100.0;
    }
    if target.starts_with(norm_query) {
        let cov = norm_query.chars().count() as f64 / target.chars().count().max(1) as f64;
        return 92.0 + 7.0 * cov;
    }
    if target.contains(norm_query) {
        let cov = norm_query.chars().count() as f64 / target.chars().count().max(1) as f64;
        return 80.0 + 14.0 * cov;
    }

    // Whole-string Levenshtein similarity
    let whole = normalized_levenshtein(norm_query, target) * 100.0;

    // Word-level best match for multi-word names (e.g. "كوم حماد" vs "سنترال كوم حماده")
    let q_words: Vec<&str> = norm_query.split_whitespace().collect();
    let t_words: Vec<&str> = target.split_whitespace().collect();
    let mut token_score = 0.0_f64;

    if !q_words.is_empty() && !t_words.is_empty() {
        let mut sum = 0.0;
        for qw in &q_words {
            let best_w = t_words
                .iter()
                .map(|tw| {
                    if tw.contains(qw) {
                        0.92
                    } else {
                        normalized_levenshtein(qw, tw)
                    }
                })
                .fold(0.0_f64, f64::max);
            sum += best_w;
        }
        token_score = (sum / q_words.len() as f64) * 88.0;
    }

    whole.max(token_score)
}

pub fn score_candidate(norm_query: &str, raw_name: &str, is_file: bool) -> f64 {
    let norm_full = normalize_text(raw_name);
    let mut best = score_target(norm_query, &norm_full);

    if is_file {
        if let Some(stem) = Path::new(raw_name).file_stem().and_then(|s| s.to_str()) {
            let norm_stem = normalize_text(stem);
            if !norm_stem.is_empty() && norm_stem != norm_full {
                best = best.max(score_target(norm_query, &norm_stem));
            }
        }
    }

    (best * 100.0).round() / 100.0
}

fn folder_stats(folder: &Path) -> (usize, u64) {
    let mut count = 0usize;
    let mut total_bytes = 0u64;
    for entry in WalkDir::new(folder).into_iter().filter_map(|e| e.ok()) {
        if entry.file_type().is_file() {
            count += 1;
            if let Ok(meta) = entry.metadata() {
                total_bytes += meta.len();
            }
        }
    }
    (count, total_bytes)
}

pub fn suggest_items(
    data_dir: &Path,
    query: &str,
    limit: usize,
) -> Vec<SearchSuggestion> {
    let norm_query = normalize_text(query);
    if norm_query.is_empty() || !data_dir.exists() {
        return Vec::new();
    }

    let min_threshold = if norm_query.chars().count() <= 2 {
        75.0
    } else {
        52.0
    };

    let mut results: Vec<SearchSuggestion> = Vec::new();

    for entry in WalkDir::new(data_dir)
        .min_depth(1)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        let path = entry.path();
        let rel = match path.strip_prefix(data_dir) {
            Ok(r) => r,
            Err(_) => continue,
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        let name = entry.file_name().to_string_lossy().to_string();
        let parent_folder = rel
            .parent()
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();

        if entry.file_type().is_dir() {
            let score = score_candidate(&norm_query, &name, false);
            if score >= min_threshold {
                let (file_count, size_bytes) = folder_stats(path);
                results.push(SearchSuggestion {
                    name,
                    item_type: "folder".into(),
                    relative_path: rel_str,
                    parent_folder,
                    extension: String::new(),
                    size_bytes,
                    file_count,
                    score,
                });
            }
        } else if entry.file_type().is_file() {
            let score = score_candidate(&norm_query, &name, true);
            if score >= min_threshold {
                let size_bytes = entry.metadata().map(|m| m.len()).unwrap_or(0);
                let extension = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.to_lowercase())
                    .unwrap_or_default();
                results.push(SearchSuggestion {
                    name,
                    item_type: "file".into(),
                    relative_path: rel_str,
                    parent_folder,
                    extension,
                    size_bytes,
                    file_count: 1,
                    score,
                });
            }
        }
    }

    results.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                let a_rank = if a.item_type == "folder" { 0 } else { 1 };
                let b_rank = if b.item_type == "folder" { 0 } else { 1 };
                a_rank.cmp(&b_rank)
            })
            .then_with(|| a.name.len().cmp(&b.name.len()))
    });

    results.truncate(limit);
    results
}

pub struct HistoryManager {
    history_file: PathBuf,
    lock: Mutex<()>,
}

impl HistoryManager {
    pub fn new(app_data_dir: &Path) -> Self {
        let _ = fs::create_dir_all(app_data_dir);
        Self {
            history_file: app_data_dir.join("history.json"),
            lock: Mutex::new(()),
        }
    }

    fn load_all(&self) -> HashMap<String, Vec<RecentSearchEntry>> {
        if !self.history_file.exists() {
            return HashMap::new();
        }
        fs::read_to_string(&self.history_file)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn save_all(&self, map: &HashMap<String, Vec<RecentSearchEntry>>) -> Result<(), String> {
        let json = serde_json::to_string_pretty(map)
            .map_err(|e| format!("Failed to serialize history: {e}"))?;
        fs::write(&self.history_file, json).map_err(|e| format!("Failed to save history: {e}"))
    }

    pub fn get_recent(&self, user_id: &str, limit: usize) -> Vec<RecentSearchEntry> {
        let _guard = self.lock.lock().unwrap();
        let all = self.load_all();
        all.get(user_id)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .take(limit)
            .collect()
    }

    pub fn record(
        &self,
        user_id: &str,
        query: &str,
        item_type: Option<String>,
        relative_path: Option<String>,
    ) -> Result<Vec<RecentSearchEntry>, String> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok(self.get_recent(user_id, 10));
        }

        let _guard = self.lock.lock().unwrap();
        let mut all = self.load_all();
        let list = all.entry(user_id.to_string()).or_default();

        // Deduplicate by normalized query
        let norm_new = normalize_text(trimmed);
        list.retain(|e| normalize_text(&e.query) != norm_new);

        list.insert(
            0,
            RecentSearchEntry {
                query: trimmed.to_string(),
                item_type,
                relative_path,
                timestamp: Utc::now().to_rfc3339(),
            },
        );
        list.truncate(20);

        let top = list.iter().take(10).cloned().collect();
        self.save_all(&all)?;
        Ok(top)
    }

    pub fn remove(&self, user_id: &str, query: &str) -> Result<Vec<RecentSearchEntry>, String> {
        let _guard = self.lock.lock().unwrap();
        let mut all = self.load_all();
        if let Some(list) = all.get_mut(user_id) {
            let norm = normalize_text(query);
            list.retain(|e| normalize_text(&e.query) != norm);
        }
        let top = all
            .get(user_id)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .take(10)
            .collect();
        self.save_all(&all)?;
        Ok(top)
    }

    pub fn clear(&self, user_id: &str) -> Result<(), String> {
        let _guard = self.lock.lock().unwrap();
        let mut all = self.load_all();
        all.remove(user_id);
        self.save_all(&all)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arabic_normalization_and_suggestions() {
        assert_eq!(normalize_text("الخدمة الشاملة"), normalize_text("الخدمه الشامله"));
        assert_eq!(normalize_text("سنترال كوم حمادة"), normalize_text("سنترال كوم حماده"));

        let data_dir = Path::new(r"D:\Yousef\file_retriever\data");
        if data_dir.exists() {
            let hits = suggest_items(data_dir, "كوم حماد", 5);
            assert!(!hits.is_empty());
            let exact = suggest_items(data_dir, "الخدمه الشامله", 5);
            assert_eq!(exact[0].item_type, "folder");
            assert_eq!(exact[0].score, 100.0);
        }
    }
}

"""Core file and folder retrieval engine.

Designed to be UI-agnostic so it can be imported directly by a desktop app,
CLI, or API layer later.
"""

from __future__ import annotations

import re
from dataclasses import dataclass, field
from pathlib import Path
from typing import Literal

from rapidfuzz import fuzz

from app.config import settings

# Arabic diacritics (tashkeel) and tatweel
_ARABIC_DIACRITICS_RE = re.compile(r"[\u064B-\u065F\u0670\u0640]")
# Non-alphanumeric separators (keep Arabic & Latin letters and digits)
_SEPARATORS_RE = re.compile(r"[^\w\u0600-\u06FF]+", re.UNICODE)
_WHITESPACE_RE = re.compile(r"\s+")

_ARABIC_CHAR_MAP = str.maketrans(
    {
        "أ": "ا",
        "إ": "ا",
        "آ": "ا",
        "ٱ": "ا",
        "ة": "ه",
        "ى": "ي",
        "ؤ": "و",
        "ئ": "ي",
    }
)


def normalize_text(text: str) -> str:
    """Normalize Arabic/Latin text for consistent exact and fuzzy matching."""
    if not text:
        return ""
    cleaned = text.strip().lower()
    cleaned = _ARABIC_DIACRITICS_RE.sub("", cleaned)
    cleaned = cleaned.translate(_ARABIC_CHAR_MAP)
    cleaned = _SEPARATORS_RE.sub(" ", cleaned)
    cleaned = _WHITESPACE_RE.sub(" ", cleaned).strip()
    return cleaned


@dataclass(frozen=True)
class RetrievalResult:
    """Structured result returned by the core retriever."""

    found: Literal[0, 1]
    query: str
    match_type: Literal["folder", "file", "none"] = "none"
    matched_name: str | None = None
    matched_path: Path | None = None
    files: list[Path] = field(default_factory=list)
    score: float = 0.0


class FileRetriever:
    """Searches and retrieves folders and files under a configured root directory."""

    def __init__(
        self,
        data_dir: Path | str | None = None,
        fuzzy_threshold: int | None = None,
    ) -> None:
        self.data_dir = Path(data_dir) if data_dir is not None else settings.data_dir
        self.fuzzy_threshold = (
            fuzzy_threshold
            if fuzzy_threshold is not None
            else settings.fuzzy_match_threshold
        )

    def list_folders(self) -> list[Path]:
        """Return all directories under data_dir (recursively)."""
        if not self.data_dir.exists():
            return []
        return sorted(
            (p for p in self.data_dir.rglob("*") if p.is_dir()),
            key=lambda p: p.as_posix().lower(),
        )

    def list_files(self, folder: Path | None = None) -> list[Path]:
        """Return all files under the given folder (or data_dir if omitted)."""
        root = folder if folder is not None else self.data_dir
        if not root.exists():
            return []
        return sorted(
            (p for p in root.rglob("*") if p.is_file()),
            key=lambda p: p.as_posix().lower(),
        )

    def _score_candidate(
        self,
        norm_query: str,
        raw_name: str,
        is_file: bool,
    ) -> float:
        """Compute a similarity score in [0, 100] between query and a file/folder name."""
        targets = [normalize_text(raw_name)]
        if is_file:
            stem_norm = normalize_text(Path(raw_name).stem)
            if stem_norm and stem_norm not in targets:
                targets.append(stem_norm)

        best_score = 0.0
        for target in targets:
            if not target:
                continue

            # 1. Exact normalized match
            if norm_query == target:
                return 100.0

            # 2. Substring match (for queries of at least 3 chars)
            if len(norm_query) >= 3 and norm_query in target:
                coverage = len(norm_query) / len(target)
                sub_score = 85.0 + 14.0 * coverage
                if sub_score > best_score:
                    best_score = sub_score
                continue

            # 3. Fuzzy whole-string / token-sorted match
            ratio_score = float(fuzz.ratio(norm_query, target))
            token_sort_score = float(fuzz.token_sort_ratio(norm_query, target))
            candidate_score = max(ratio_score, token_sort_score)

            # 4. Stricter partial fuzzy match for queries >= 5 chars with minor typos
            if len(norm_query) >= 5 and len(norm_query) <= len(target):
                partial_score = float(fuzz.partial_ratio(norm_query, target))
                if partial_score >= max(self.fuzzy_threshold + 15, 85):
                    candidate_score = max(candidate_score, partial_score * 0.9)

            if candidate_score > best_score:
                best_score = candidate_score

        return round(best_score, 2)

    def _is_exact_match(
        self,
        norm_query: str,
        raw_name: str,
        is_file: bool,
    ) -> bool:
        """Check whether norm_query matches the normalized name (or file stem)."""
        if norm_query == normalize_text(raw_name):
            return True
        if is_file and norm_query == normalize_text(Path(raw_name).stem):
            return True
        return False

    def search(
        self,
        query: str,
        limit: int = 10,
        fuzzy: bool = True,
    ) -> list[RetrievalResult]:
        """Search all folders and files and return ranked matches."""
        norm_query = normalize_text(query)
        if not norm_query or not self.data_dir.exists():
            return []

        matches: list[RetrievalResult] = []

        for folder_path in self.list_folders():
            if fuzzy:
                score = self._score_candidate(norm_query, folder_path.name, is_file=False)
                matched = score >= self.fuzzy_threshold
            else:
                matched = self._is_exact_match(norm_query, folder_path.name, is_file=False)
                score = 100.0 if matched else 0.0

            if matched:
                matches.append(
                    RetrievalResult(
                        found=1,
                        query=query,
                        match_type="folder",
                        matched_name=folder_path.name,
                        matched_path=folder_path,
                        files=self.list_files(folder_path),
                        score=score,
                    )
                )

        for file_path in self.list_files():
            if fuzzy:
                score = self._score_candidate(norm_query, file_path.name, is_file=True)
                matched = score >= self.fuzzy_threshold
            else:
                matched = self._is_exact_match(norm_query, file_path.name, is_file=True)
                score = 100.0 if matched else 0.0

            if matched:
                matches.append(
                    RetrievalResult(
                        found=1,
                        query=query,
                        match_type="file",
                        matched_name=file_path.name,
                        matched_path=file_path,
                        files=[file_path],
                        score=score,
                    )
                )

        # Sort by highest score; break ties by preferring folders over files, then shorter name
        matches.sort(
            key=lambda r: (
                -r.score,
                0 if r.match_type == "folder" else 1,
                len(r.matched_name or ""),
            )
        )
        return matches[:limit]

    def retrieve(self, query: str, fuzzy: bool = False) -> RetrievalResult:
        """Retrieve the best matching folder or file for the given name."""
        results = self.search(query, limit=1, fuzzy=fuzzy)
        if not results:
            return RetrievalResult(found=0, query=query)
        return results[0]

    def exists(self, query: str, fuzzy: bool = False) -> Literal[0, 1]:
        """Core check: return 1 if a matching folder or file exists, else 0."""
        return self.retrieve(query, fuzzy=fuzzy).found


def check_exists(
    query: str,
    data_dir: Path | str | None = None,
    fuzzy: bool = False,
    fuzzy_threshold: int | None = None,
) -> Literal[0, 1]:
    """Convenience function: returns 1 if folder/file exists, otherwise 0."""
    return FileRetriever(data_dir=data_dir, fuzzy_threshold=fuzzy_threshold).exists(
        query, fuzzy=fuzzy
    )


def retrieve_item(
    query: str,
    data_dir: Path | str | None = None,
    fuzzy: bool = False,
    fuzzy_threshold: int | None = None,
) -> RetrievalResult:
    """Convenience function: returns full RetrievalResult (with found=1 or 0 and files)."""
    return FileRetriever(data_dir=data_dir, fuzzy_threshold=fuzzy_threshold).retrieve(
        query, fuzzy=fuzzy
    )

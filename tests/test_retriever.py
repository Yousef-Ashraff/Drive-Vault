from pathlib import Path
import pytest

from app.retriever import FileRetriever, check_exists, normalize_text, retrieve_item

REAL_DATA_DIR = Path(r"D:\Yousef\file_retriever\data")


def test_normalize_text_arabic_and_punctuation():
    assert normalize_text("الخدمة الشاملة") == normalize_text("الخدمه الشامله")
    assert normalize_text("سنترال كوم حمادة") == normalize_text("سنترال كوم حماده")
    assert normalize_text("كوم حمادة--بعد السكة)") == "كوم حماده بعد السكه"
    assert normalize_text("  إختبار أ ب آ ى  ") == "اختبار ا ب ا ي"
    assert normalize_text("   ") == ""


@pytest.mark.skipif(not REAL_DATA_DIR.exists(), reason="Real data folder not present")
class TestRealData:
    def setup_method(self):
        self.retriever = FileRetriever(data_dir=REAL_DATA_DIR)

    @pytest.mark.parametrize(
        "query",
        [
            "الخدمة الشاملة",
            "الخدمه الشامله",
            "سنترال كوم حمادة",
            "سنترال كوم حماده",
            "كوم حمادة.kmz",
            "كوم حمادة",
            "تخطيط خدمة شاملةدمنهور شرقV.2.dwg",
            "تخطيط خدمة شاملةدمنهور شرقV.2",
            "6وحدات بعد السكة كوم حمادة- بيان المتابعة.xlsx",
            "كوم حمادة--بعد السكة).dwg",
        ],
    )
    def test_existing_items_return_1(self, query: str):
        assert self.retriever.exists(query) == 1

    @pytest.mark.parametrize(
        "query",
        [
            "بيان المتابعة",
            "كوم حماد",
            "تخطيط خدمة شاملة",
        ],
    )
    def test_fuzzy_and_partial_queries_return_1(self, query: str):
        assert self.retriever.exists(query, fuzzy=True) == 1

    @pytest.mark.parametrize(
        "query",
        [
            "",
            "   ",
            "ملف غير موجود",
            "مجلد اخر تماما",
            "nonexistent_folder",
            "report_2026.pdf",
            "xyz123",
        ],
    )
    def test_missing_items_return_0(self, query: str):
        assert self.retriever.exists(query) == 0

    def test_retrieve_folder_returns_all_files(self):
        result = self.retriever.retrieve("سنترال كوم حمادة")
        assert result.found == 1
        assert result.match_type == "folder"
        assert result.matched_name == "سنترال كوم حمادة"
        assert len(result.files) == 3

        result2 = self.retriever.retrieve("الخدمة الشاملة")
        assert result2.found == 1
        assert result2.match_type == "folder"
        assert len(result2.files) == 1

    def test_retrieve_single_file(self):
        result = self.retriever.retrieve("كوم حمادة.kmz")
        assert result.found == 1
        assert result.match_type == "file"
        assert result.matched_name == "كوم حمادة.kmz"
        assert len(result.files) == 1
        assert result.files[0].name == "كوم حمادة.kmz"


def test_isolated_temp_data(tmp_path: Path):
    folder_x = tmp_path / "Folder X"
    folder_y = tmp_path / "Folder Y"
    folder_x.mkdir()
    folder_y.mkdir()
    (folder_x / "alpha.txt").write_text("a", encoding="utf-8")
    (folder_x / "beta.pdf").write_text("b", encoding="utf-8")
    (folder_y / "gamma.xlsx").write_text("c", encoding="utf-8")

    assert check_exists("Folder X", data_dir=tmp_path) == 1
    assert check_exists("alpha.txt", data_dir=tmp_path) == 1
    assert check_exists("gamma", data_dir=tmp_path) == 1
    assert check_exists("Folder Z", data_dir=tmp_path) == 0
    assert check_exists("missing.docx", data_dir=tmp_path) == 0

    res = retrieve_item("Folder X", data_dir=tmp_path)
    assert res.found == 1
    assert res.match_type == "folder"
    assert {p.name for p in res.files} == {"alpha.txt", "beta.pdf"}

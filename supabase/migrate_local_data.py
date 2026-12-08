"""Migrate existing local folders and files from DATA_DIR into Supabase.

Uses only httpx + python-dotenv (already installed in D:\Yousef\file_retriever\venv).
Authenticates as a normal Supabase user (using SUPABASE_ANON_KEY + RLS), so you
never need to expose a service_role key.

Usage:
    D:\Yousef\file_retriever\venv\Scripts\python.exe supabase\migrate_local_data.py
"""

from __future__ import annotations

import argparse
import getpass
import hashlib
import mimetypes
import os
import re
import sys
import uuid
from datetime import datetime, timezone
from pathlib import Path

import httpx
from dotenv import load_dotenv

_ARABIC_DIACRITICS_RE = re.compile(r"[\u064B-\u065F\u0670\u0640]")
_SEPARATORS_RE = re.compile(r"[^\w\u0600-\u06FF]+", re.UNICODE)
_WHITESPACE_RE = re.compile(r"\s+")
_ARABIC_MAP = str.maketrans(
    {
        "أ": "ا",
        "إ": "ا",
        "آ": "ا",
        "ٱ": "ا",
        "ة": "ه",
        "ى": "ي",
        "ئ": "ي",
        "ؤ": "و",
    }
)


def normalize_text(text: str) -> str:
    cleaned = text.strip().lower()
    cleaned = _ARABIC_DIACRITICS_RE.sub("", cleaned)
    cleaned = cleaned.translate(_ARABIC_MAP)
    cleaned = _SEPARATORS_RE.sub(" ", cleaned)
    return _WHITESPACE_RE.sub(" ", cleaned).strip()


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def main() -> None:
    if hasattr(sys.stdout, "reconfigure"):
        sys.stdout.reconfigure(encoding="utf-8")

    project_root = Path(__file__).resolve().parent.parent
    load_dotenv(project_root / ".env")

    parser = argparse.ArgumentParser(description="Upload local Drive Vault folders to Supabase.")
    parser.add_argument("--email", help="Supabase account email (created in the app or Dashboard)")
    parser.add_argument("--password", help="Supabase account password")
    parser.add_argument("--data-dir", default=os.getenv("DATA_DIR", str(project_root / "data")))
    args = parser.parse_args()

    url = (os.getenv("SUPABASE_URL") or "").strip().rstrip("/")
    anon_key = (os.getenv("SUPABASE_ANON_KEY") or "").strip()
    bucket = (os.getenv("SUPABASE_BUCKET") or "drive-vault").strip()
    data_dir = Path(args.data_dir)

    if not url or not anon_key:
        print("ERROR: Please set SUPABASE_URL and SUPABASE_ANON_KEY in .env first.")
        sys.exit(1)

    if not data_dir.exists():
        print(f"ERROR: DATA_DIR does not exist: {data_dir}")
        sys.exit(1)

    email = args.email or input("Supabase account email: ").strip()
    password = args.password or getpass.getpass("Supabase account password: ")

    client = httpx.Client(timeout=120.0)

    # 1. Sign in via Supabase Auth
    auth_resp = client.post(
        f"{url}/auth/v1/token?grant_type=password",
        headers={"apikey": anon_key, "Content-Type": "application/json"},
        json={"email": email, "password": password},
    )
    if auth_resp.status_code != 200:
        print(f"Sign-in failed ({auth_resp.status_code}): {auth_resp.text}")
        sys.exit(1)

    auth_data = auth_resp.json()
    access_token = auth_data["access_token"]
    user_meta = auth_data.get("user", {}).get("user_metadata", {})
    actor = user_meta.get("username") or email.split("@")[0]

    headers = {
        "apikey": anon_key,
        "Authorization": f"Bearer {access_token}",
        "Content-Type": "application/json",
    }

    print(f"Signed in as '{actor}'. Scanning {data_dir} ...")

    now_iso = datetime.now(timezone.utc).isoformat()
    folders = sorted(p for p in data_dir.iterdir() if p.is_dir())
    if not folders:
        print("No local folders found to migrate.")
        return

    for folder_path in folders:
        folder_name = folder_path.name
        norm_folder = normalize_text(folder_name)

        # Check if folder already exists in Postgres
        existing_resp = client.get(
            f"{url}/rest/v1/folders",
            headers=headers,
            params={"normalized_name": f"eq.{norm_folder}", "select": "id,name"},
        )
        existing_resp.raise_for_status()
        existing_rows = existing_resp.json()

        if existing_rows:
            folder_id = existing_rows[0]["id"]
            print(f"\n[Folder exists] {folder_name} (id={folder_id})")
        else:
            create_resp = client.post(
                f"{url}/rest/v1/folders",
                headers={**headers, "Prefer": "return=representation"},
                json={
                    "name": folder_name,
                    "normalized_name": norm_folder,
                    "created_by": actor,
                    "created_at": now_iso,
                    "uploaded_by": actor,
                    "uploaded_at": now_iso,
                    "modified_by": actor,
                    "modified_at": now_iso,
                },
            )
            create_resp.raise_for_status()
            folder_id = create_resp.json()[0]["id"]
            print(f"\n[Created folder] {folder_name} (id={folder_id})")
            client.post(
                f"{url}/rest/v1/activity_log",
                headers=headers,
                json={
                    "target_type": "folder",
                    "target_id": folder_id,
                    "action": "Migrated folder",
                    "actor": actor,
                    "details": "Migrated from local storage",
                },
            )

        # Load existing files inside this folder
        ex_files_resp = client.get(
            f"{url}/rest/v1/files",
            headers=headers,
            params={"folder_id": f"eq.{folder_id}", "select": "relative_in_folder"},
        )
        ex_files_resp.raise_for_status()
        existing_rels = {r["relative_in_folder"].lower() for r in ex_files_resp.json()}

        local_files = sorted(p for p in folder_path.rglob("*") if p.is_file())
        for file_path in local_files:
            rel_in_folder = file_path.relative_to(folder_path).as_posix()
            if rel_in_folder.lower() in existing_rels:
                print(f"  [Skip existing] {rel_in_folder}")
                continue

            file_id = str(uuid.uuid4())
            ext = file_path.suffix.lstrip(".").lower()
            safe_ext = "".join(ch for ch in ext if ch.isalnum())[:12]
            storage_key = f"{folder_id}/{file_id}" + (f".{safe_ext}" if safe_ext else "")
            content_type = mimetypes.guess_type(file_path.name)[0] or "application/octet-stream"
            file_hash = sha256_file(file_path)
            size_bytes = file_path.stat().st_size

            print(f"  [Uploading] {rel_in_folder} ({size_bytes:,} bytes) -> {storage_key}")
            with file_path.open("rb") as fh:
                up_resp = client.post(
                    f"{url}/storage/v1/object/{bucket}/{storage_key}",
                    headers={
                        "apikey": anon_key,
                        "Authorization": f"Bearer {access_token}",
                        "Content-Type": content_type,
                        "x-upsert": "true",
                    },
                    content=fh.read(),
                )
            if up_resp.status_code not in (200, 201):
                print(f"    ERROR uploading to Storage ({up_resp.status_code}): {up_resp.text}")
                continue

            ins_resp = client.post(
                f"{url}/rest/v1/files",
                headers={**headers, "Prefer": "return=representation"},
                json={
                    "id": file_id,
                    "folder_id": folder_id,
                    "name": file_path.name,
                    "relative_in_folder": rel_in_folder,
                    "normalized_name": normalize_text(file_path.name),
                    "storage_key": storage_key,
                    "extension": ext,
                    "size_bytes": size_bytes,
                    "sha256": file_hash,
                    "created_by": actor,
                    "created_at": now_iso,
                    "uploaded_by": actor,
                    "uploaded_at": now_iso,
                    "modified_by": actor,
                    "modified_at": now_iso,
                },
            )
            if ins_resp.status_code not in (200, 201):
                print(f"    ERROR saving file row ({ins_resp.status_code}): {ins_resp.text}")
                continue

            client.post(
                f"{url}/rest/v1/activity_log",
                headers=headers,
                json={
                    "target_type": "file",
                    "target_id": file_id,
                    "action": "Migrated file",
                    "actor": actor,
                    "details": f"Migrated into '{folder_name}'",
                },
            )

    print("\nMigration finished! Launch file_retriever.exe to see your data in Supabase Cloud.")


if __name__ == "__main__":
    main()

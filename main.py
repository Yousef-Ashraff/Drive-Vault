"""CLI entry point for testing the core file/folder retrieval process.

Usage:
    # Interactive mode (prints 1 if found, 0 if not):
    python main.py

    # Single query mode:
    python main.py "سنترال كوم حمادة"

    # Show matched path and files in addition to 1/0:
    python main.py --details "سنترال كوم حمادة"
"""

from __future__ import annotations

import argparse
import sys

from app.retriever import FileRetriever


def _configure_utf8_io() -> None:
    """Ensure Arabic filenames display and read cleanly on Windows consoles."""
    if hasattr(sys.stdout, "reconfigure"):
        sys.stdout.reconfigure(encoding="utf-8")
    if hasattr(sys.stdin, "reconfigure"):
        sys.stdin.reconfigure(encoding="utf-8")


def _print_result(
    retriever: FileRetriever, query: str, show_details: bool, fuzzy: bool
) -> None:
    if not show_details:
        print(retriever.exists(query, fuzzy=fuzzy))
        return

    result = retriever.retrieve(query, fuzzy=fuzzy)
    print(result.found)
    if result.found == 1:
        print(f"  type : {result.match_type}")
        print(f"  match: {result.matched_name} (score: {result.score})")
        print(f"  path : {result.matched_path}")
        print(f"  files ({len(result.files)}):")
        for file_path in result.files:
            print(f"    - {file_path}")


def main() -> None:
    _configure_utf8_io()

    parser = argparse.ArgumentParser(
        description="Test the core file/folder retriever (returns 1 if exists, 0 if not)."
    )
    parser.add_argument(
        "query",
        nargs="?",
        help="Folder or file name to look up. Omit to run interactively.",
    )
    parser.add_argument(
        "--details",
        action="store_true",
        help="Print matched folder/file path and retrieved files along with 1/0.",
    )
    parser.add_argument(
        "--fuzzy",
        action="store_true",
        help="Enable fuzzy/partial matching in addition to exact normalized matching.",
    )
    parser.add_argument(
        "--data-dir",
        default=None,
        help="Optional override for the root data directory.",
    )
    args = parser.parse_args()

    retriever = FileRetriever(data_dir=args.data_dir)

    if args.query is not None:
        _print_result(
            retriever, args.query, show_details=args.details, fuzzy=args.fuzzy
        )
        return

    print(f"Data directory: {retriever.data_dir}")
    print("Enter a folder or file name (type 'exit' or 'q' to quit):")
    while True:
        try:
            query = input("> ").strip()
        except (EOFError, KeyboardInterrupt):
            print()
            break
        if query.lower() in {"exit", "quit", "q"}:
            break
        _print_result(retriever, query, show_details=args.details, fuzzy=args.fuzzy)


if __name__ == "__main__":
    main()

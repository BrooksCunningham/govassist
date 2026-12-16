#!/usr/bin/env python3
"""
Scraper for City of Youngsville official City Council Minutes and Agenda Packet PDFs.

Sources:
  1. https://www.youngsville.us/livestream/ (current-year Agenda Packets and Approved Minutes)
  2. https://www.youngsville.us/city-services/archived-minutes/ (historical Approved Minutes)

Extracts clean UTF-8 text from PDFs into `meeting_documents/` incrementally and
non-destructively (existing files are never wiped on network errors), and builds
`notebooklm_source.txt`.
"""

from __future__ import annotations

import argparse
import io
import os
import re
import sys
import time
from dataclasses import dataclass
from datetime import date, datetime
from pathlib import Path
from typing import Iterable, Optional
from urllib.parse import urljoin, urlparse

import requests
from bs4 import BeautifulSoup
from pypdf import PdfReader

# --- Configuration ------------------------------------------------------------

LIVESTREAM_URL = "https://www.youngsville.us/livestream/"
ARCHIVED_MINUTES_URL = "https://www.youngsville.us/city-services/archived-minutes/"
ALLOWED_HOSTS = frozenset({"www.youngsville.us", "youngsville.us"})

DEFAULT_OUTPUT_DIR = Path("./meeting_documents")
OUTPUT_FILE = Path("notebooklm_source.txt")
DEFAULT_MIN_YEAR = 2024

MAX_MINUTES_PDF_BYTES = 10 * 1024 * 1024   # 10 MiB cap for Minutes PDFs
MAX_AGENDA_PDF_BYTES = 25 * 1024 * 1024    # 25 MiB cap for Agenda Packet PDFs
MAX_AGENDA_PDF_PAGES = 10                  # First N pages of large Agenda Packets (skip scanned maps/plats)

MAX_RETRIES = 4
REQUEST_TIMEOUT_SECS = 30
POLITE_DELAY_SECS = 1.5
RETRYABLE_STATUS_CODES = frozenset({429, 500, 502, 503, 504})

WINDOWS_RESERVED_NAMES = frozenset(
    {
        "CON", "PRN", "AUX", "NUL",
        *(f"COM{i}" for i in range(1, 10)),
        *(f"LPT{i}" for i in range(1, 10)),
    }
)

HEADERS = {
    "User-Agent": "govassist-civic-archiver/1.0 (+https://github.com/BrooksCunningham/govassist)",
    "Accept": "*/*",
    "Connection": "close",
}


@dataclass(frozen=True)
class MeetingDocument:
    meeting_date: date
    meeting_kind: str   # "regular" | "special" | "public_hearing"
    doc_type: str       # "minutes" | "agenda"
    label: str
    url: str

    @property
    def filename(self) -> str:
        raw = f"{self.meeting_date.isoformat()}_{self.meeting_kind}_{self.doc_type}"
        return f"{sanitize_filename(raw)}.txt"


# --- Validation & Sanitization ------------------------------------------------

def validate_youngsville_url(url: str, base_url: str, require_pdf: bool = False) -> Optional[str]:
    """Resolves `url` against `base_url` and validates HTTPS + allowlisted youngsville.us host."""
    resolved = urljoin(base_url, url.strip())
    parsed = urlparse(resolved)
    if parsed.scheme != "https":
        return None
    host = (parsed.hostname or "").lower()
    if host not in ALLOWED_HOSTS:
        return None
    if require_pdf and not parsed.path.lower().endswith(".pdf"):
        return None
    return resolved


def sanitize_filename(text: str, max_length: int = 100) -> str:
    """Sanitizes text into a safe single-component filename stem."""
    sanitized = text.replace(":", "").replace(",", "").replace("/", "-")
    sanitized = sanitized.replace("\\", "-").replace("?", "").replace("*", "")
    sanitized = sanitized.replace('"', "").replace("<", "").replace(">", "")
    sanitized = sanitized.replace("|", "-").replace(" ", "_")
    sanitized = re.sub(r"[^\w\-.]", "", sanitized)
    while ".." in sanitized:
        sanitized = sanitized.replace("..", ".")
    sanitized = sanitized.lstrip(".-").rstrip(".")
    if len(sanitized) > max_length:
        sanitized = sanitized[:max_length].rstrip(".")
    if not sanitized or sanitized.upper() in WINDOWS_RESERVED_NAMES:
        return "document"
    return sanitized


def safe_output_path(output_dir: Path, filename: str) -> Path:
    """Resolves `output_dir / filename` and enforces directory containment."""
    base = output_dir.resolve()
    target = (base / filename).resolve()
    if not target.is_relative_to(base):
        raise ValueError(f"Refusing to write outside target directory: {target}")
    return target


def parse_us_date(raw: str) -> Optional[date]:
    """Parses US dates such as '11/12/2026', '10/8/26', or '1/9/2025'."""
    match = re.search(r"\b(\d{1,2})/(\d{1,2})/(\d{2,4})\b", raw.strip())
    if not match:
        return None
    month, day, year_str = int(match.group(1)), int(match.group(2)), match.group(3)
    year = int(year_str)
    if len(year_str) == 2:
        year += 2000 if year < 70 else 1900
    try:
        return date(year, month, day)
    except ValueError:
        return None


def infer_meeting_kind(text: str, url: str) -> str:
    combined = f"{text} {url}".lower()
    if "special" in combined:
        return "special"
    if "public hearing" in combined or "public-hearing" in combined or "public_hearing" in combined:
        return "public_hearing"
    return "regular"


# --- HTML Parsers -------------------------------------------------------------

def parse_livestream_page(html_content: str, base_url: str = LIVESTREAM_URL) -> list[MeetingDocument]:
    """Extracts 2026+ Agenda and Minutes PDF links from youngsville.us/livestream/."""
    soup = BeautifulSoup(html_content, "html.parser")
    docs: list[MeetingDocument] = []

    for item in soup.select(".fl-list-item"):
        heading_el = item.select_one(".fl-list-item-heading")
        if not heading_el:
            continue
        heading_text = heading_el.get_text(" ", strip=True)
        meeting_dt = parse_us_date(heading_text)
        if not meeting_dt:
            continue

        for link in item.find_all("a", href=True):
            link_text = link.get_text(" ", strip=True)
            low = link_text.lower()
            if "minute" in low:
                doc_type = "minutes"
            elif "agenda" in low:
                doc_type = "agenda"
            else:
                continue

            valid_url = validate_youngsville_url(link["href"], base_url, require_pdf=True)
            if not valid_url:
                continue

            kind = infer_meeting_kind(f"{heading_text} {link_text}", valid_url)
            docs.append(
                MeetingDocument(
                    meeting_date=meeting_dt,
                    meeting_kind=kind,
                    doc_type=doc_type,
                    label=f"{meeting_dt.isoformat()} {kind.replace('_', ' ').title()} {doc_type.title()}",
                    url=valid_url,
                )
            )

    return docs


def parse_archived_minutes_page(
    html_content: str,
    min_year: int = DEFAULT_MIN_YEAR,
    base_url: str = ARCHIVED_MINUTES_URL,
) -> list[MeetingDocument]:
    """Extracts historical Approved Minutes PDF links from youngsville.us/city-services/archived-minutes/."""
    soup = BeautifulSoup(html_content, "html.parser")
    docs: list[MeetingDocument] = []

    for link in soup.find_all("a", href=True):
        link_text = link.get_text(" ", strip=True)
        href = link["href"]
        valid_url = validate_youngsville_url(href, base_url, require_pdf=True)
        if not valid_url:
            continue

        meeting_dt = parse_us_date(link_text)
        if not meeting_dt or meeting_dt.year < min_year:
            continue

        low_combined = f"{link_text} {valid_url}".lower()
        if "minute" not in low_combined and "council meeting" not in low_combined:
            continue

        kind = infer_meeting_kind(link_text, valid_url)
        docs.append(
            MeetingDocument(
                meeting_date=meeting_dt,
                meeting_kind=kind,
                doc_type="minutes",
                label=link_text or f"{meeting_dt.isoformat()} Minutes",
                url=valid_url,
            )
        )

    return docs


def deduplicate_documents(docs: Iterable[MeetingDocument]) -> list[MeetingDocument]:
    """Deduplicates by target filename, keeping the first-seen entry (livestream takes priority)."""
    seen: dict[str, MeetingDocument] = {}
    for doc in docs:
        key = doc.filename
        if key not in seen:
            seen[key] = doc
    # Order minutes before agendas, newest date first
    return sorted(
        seen.values(),
        key=lambda d: (d.meeting_date, 1 if d.doc_type == "minutes" else 0, d.filename),
        reverse=True,
    )


# --- HTTP & PDF Extraction ----------------------------------------------------

def fetch_with_retry(
    url: str,
    max_bytes: Optional[int] = None,
) -> Optional[bytes]:
    """Fetches `url` with bounded size, fresh connections (`Connection: close` for Sucuri proxy
    reliability), and exponential backoff on transient origin errors."""
    for attempt in range(MAX_RETRIES + 1):
        try:
            with requests.get(url, headers=HEADERS, stream=True, timeout=REQUEST_TIMEOUT_SECS) as resp:
                if resp.status_code in RETRYABLE_STATUS_CODES and attempt < MAX_RETRIES:
                    delay = 2 ** (attempt + 1)
                    print(f"  Transient HTTP {resp.status_code} for {url}; retrying in {delay}s...")
                    time.sleep(delay)
                    continue

                resp.raise_for_status()

                content_length = resp.headers.get("content-length")
                if max_bytes and content_length and content_length.isdigit():
                    if int(content_length) > max_bytes:
                        print(
                            f"  SKIP: {url} exceeds size limit "
                            f"({int(content_length):,} > {max_bytes:,} bytes)"
                        )
                        return None

                buf = bytearray()
                for chunk in resp.iter_content(chunk_size=65536):
                    if not chunk:
                        continue
                    buf.extend(chunk)
                    if max_bytes and len(buf) > max_bytes:
                        print(f"  SKIP: {url} exceeded {max_bytes:,} bytes while streaming")
                        return None
                return bytes(buf)

        except requests.RequestException as exc:
            if attempt < MAX_RETRIES:
                delay = 2 ** (attempt + 1)
                print(f"  Network error fetching {url} ({exc}); retrying in {delay}s...")
                time.sleep(delay)
                continue
            print(f"  ERROR fetching {url}: {exc}")
            return None

    return None


def extract_pdf_text(pdf_bytes: bytes, max_pages: Optional[int] = None) -> tuple[str, int, int]:
    """Extracts normalized UTF-8 text from a PDF byte buffer. Returns (text, extracted_pages, total_pages)."""
    if not pdf_bytes.startswith(b"%PDF-"):
        raise ValueError("Downloaded payload does not start with %PDF- magic header")

    reader = PdfReader(io.BytesIO(pdf_bytes))
    total_pages = len(reader.pages)
    limit = min(total_pages, max_pages) if max_pages is not None else total_pages

    page_texts: list[str] = []
    for idx in range(limit):
        raw = reader.pages[idx].extract_text() or ""
        lines = [line.strip() for line in raw.splitlines() if line.strip()]
        if lines:
            page_texts.append("\n".join(lines))

    return "\n\n".join(page_texts), limit, total_pages


def read_existing_source_url(filepath: Path) -> Optional[str]:
    """Reads the `URL:` header line from an existing scraped `.txt` file if present."""
    if not filepath.is_file():
        return None
    try:
        with filepath.open("r", encoding="utf-8", errors="ignore") as f:
            for _ in range(8):
                line = f.readline()
                if not line:
                    break
                if line.startswith("URL:"):
                    return line.split(":", 1)[1].strip()
    except OSError:
        return None
    return None


def write_text_atomic(filepath: Path, content: str) -> None:
    tmp_path = filepath.with_suffix(filepath.suffix + ".tmp")
    tmp_path.write_text(content, encoding="utf-8")
    os.replace(tmp_path, filepath)


# --- Pipeline Orchestration ---------------------------------------------------

def process_documents(
    docs: list[MeetingDocument],
    output_dir: Path,
    force: bool = False,
) -> tuple[int, int, int]:
    """Downloads and extracts each document incrementally. Returns (saved, skipped, failed)."""
    output_dir.mkdir(parents=True, exist_ok=True)
    saved = 0
    skipped = 0
    failed = 0

    for idx, doc in enumerate(docs, start=1):
        filepath = safe_output_path(output_dir, doc.filename)
        existing_url = read_existing_source_url(filepath)
        if not force and existing_url == doc.url and filepath.stat().st_size > 0:
            print(f"[{idx}/{len(docs)}] Up to date: {doc.filename}")
            skipped += 1
            continue

        print(f"[{idx}/{len(docs)}] Fetching {doc.doc_type}: {doc.label} ({doc.url})")
        max_bytes = MAX_MINUTES_PDF_BYTES if doc.doc_type == "minutes" else MAX_AGENDA_PDF_BYTES
        max_pages = None if doc.doc_type == "minutes" else MAX_AGENDA_PDF_PAGES

        pdf_bytes = fetch_with_retry(doc.url, max_bytes=max_bytes)
        if not pdf_bytes:
            failed += 1
            continue

        try:
            text_content, extracted_pages, total_pages = extract_pdf_text(pdf_bytes, max_pages=max_pages)
        except Exception as exc:
            print(f"  ERROR extracting PDF text from {doc.url}: {exc}")
            failed += 1
            continue

        if not text_content.strip():
            print(f"  WARNING: No extractable text in {doc.url} (possibly scanned image PDF); skipping.")
            failed += 1
            continue

        doc_type_title = "Official Approved Minutes" if doc.doc_type == "minutes" else "Agenda Packet"
        truncation_note = (
            f" (extracted first {extracted_pages} of {total_pages} pages)"
            if extracted_pages < total_pages
            else f" ({total_pages} pages)"
        )
        header_lines = [
            f"DOCUMENT TYPE: {doc_type_title}",
            f"MEETING DATE: {doc.meeting_date.isoformat()}",
            f"MEETING: {doc.label}",
            f"URL: {doc.url}",
            f"PAGES: {extracted_pages}/{total_pages}",
            "=" * 80,
        ]
        content_with_header = "\n".join(header_lines) + f"\n\n{text_content}\n"
        write_text_atomic(filepath, content_with_header)
        print(f"  Saved: {doc.filename} ({len(text_content):,} chars{truncation_note})")
        saved += 1

        time.sleep(POLITE_DELAY_SECS)

    return saved, skipped, failed


def combine_files(output_dir: Path, output_file: Path = OUTPUT_FILE) -> int:
    """Combines all scraped `.txt` files into `notebooklm_source.txt`. Returns combined file count."""
    txt_files = sorted(output_dir.glob("*.txt"))
    if not txt_files:
        print("WARNING: No documents found in output directory; leaving existing combined file untouched.")
        return 0

    parts = [
        "=" * 80,
        "YOUNGSVILLE CITY COUNCIL MEETING DOCUMENTS (MINUTES & AGENDAS)",
        f"Sources: {LIVESTREAM_URL}, {ARCHIVED_MINUTES_URL}",
        f"Generated: {datetime.now().astimezone().isoformat()}",
        "=" * 80,
        "\n",
    ]

    for txt_file in txt_files:
        parts.append(txt_file.read_text(encoding="utf-8"))
        parts.append("\n" + "=" * 80 + "\n")

    final_content = "\n".join(parts)
    write_text_atomic(output_file, final_content)
    print(f"Created {output_file} ({len(final_content):,} chars from {len(txt_files)} files)")
    return len(txt_files)


def parse_args(argv: Optional[list[str]] = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Scrape official Youngsville City Council Minutes and Agenda PDFs into meeting_documents/."
    )
    parser.add_argument(
        "--output-dir",
        type=Path,
        default=DEFAULT_OUTPUT_DIR,
        help=f"Output directory for extracted .txt documents (default: {DEFAULT_OUTPUT_DIR})",
    )
    parser.add_argument(
        "--min-year",
        type=int,
        default=DEFAULT_MIN_YEAR,
        help=f"Earliest year to scrape from archived minutes (default: {DEFAULT_MIN_YEAR})",
    )
    parser.add_argument(
        "--skip-archive",
        action="store_true",
        help="Only scrape youngsville.us/livestream/ (skip historical archived-minutes page)",
    )
    parser.add_argument(
        "--force",
        action="store_true",
        help="Re-download and overwrite existing files even if SOURCE_URL matches",
    )
    return parser.parse_args(argv)


def main(argv: Optional[list[str]] = None) -> int:
    args = parse_args(argv)
    print("=" * 80)
    print("YOUNGSVILLE CITY COUNCIL MINUTES & AGENDA SCRAPER")
    print("=" * 80)

    discovered: list[MeetingDocument] = []

    print(f"\nFetching livestream page: {LIVESTREAM_URL}")
    livestream_bytes = fetch_with_retry(LIVESTREAM_URL)
    if livestream_bytes:
        livestream_docs = parse_livestream_page(livestream_bytes.decode("utf-8", errors="replace"))
        print(f"  Discovered {len(livestream_docs)} document(s) from /livestream/")
        discovered.extend(livestream_docs)
    else:
        print("  WARNING: Could not fetch /livestream/; existing files will be preserved.")

    if not args.skip_archive:
        time.sleep(POLITE_DELAY_SECS)
        print(f"\nFetching archived minutes page: {ARCHIVED_MINUTES_URL} (min_year={args.min_year})")
        archive_bytes = fetch_with_retry(ARCHIVED_MINUTES_URL)
        if archive_bytes:
            archive_docs = parse_archived_minutes_page(
                archive_bytes.decode("utf-8", errors="replace"),
                min_year=args.min_year,
            )
            print(f"  Discovered {len(archive_docs)} historical minutes document(s) from /archived-minutes/")
            discovered.extend(archive_docs)
        else:
            print("  WARNING: Could not fetch /archived-minutes/; existing files will be preserved.")

    docs = deduplicate_documents(discovered)
    print(f"\nTotal unique documents to sync: {len(docs)}")

    if not docs:
        print("No documents discovered; existing meeting_documents/ left untouched.")
        return 1

    saved, skipped, failed = process_documents(docs, args.output_dir, force=args.force)
    print(f"\nSync summary: saved={saved}, skipped={skipped}, failed={failed}")

    combine_files(args.output_dir)
    return 0


if __name__ == "__main__":
    sys.exit(main())

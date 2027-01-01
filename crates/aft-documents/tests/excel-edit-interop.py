#!/usr/bin/env python3
"""Check made-up, Rust-edited Excel files with openpyxl and headless Calc.

Generate the input folder with the ignored excel_edit_interop_generate test
and AFT_EXCEL_INTEROP_DIR set to its path. This script only needs that folder,
openpyxl, and LibreOffice. It doesn't build AFT or modify the workbooks.
"""

import argparse
import csv
import datetime
import json
import re
import subprocess
import tempfile
from decimal import Decimal, InvalidOperation
from pathlib import Path

from openpyxl import load_workbook
from openpyxl.utils.cell import coordinate_to_tuple


def openpyxl_values(source, planned):
    workbook = load_workbook(source, read_only=True, data_only=False)
    differences = []
    try:
        for sheet, cells in planned.items():
            for address, (expected, *_) in cells.items():
                actual = normalize_temporal(workbook[sheet][address].value)
                if actual != expected or isinstance(actual, bool) != isinstance(expected, bool):
                    differences.append(f"{sheet}!{address}: {actual!r}, expected {expected!r}")
    finally:
        workbook.close()
    return differences


def normalize_temporal(value):
    if isinstance(value, datetime.datetime):
        return value.isoformat(sep=" ", timespec="seconds") if value.time() != datetime.time() else value.date().isoformat()
    if isinstance(value, datetime.time):
        return value.isoformat(timespec="seconds")
    if isinstance(value, datetime.timedelta):
        hours, remainder = divmod(round(value.total_seconds()), 3600)
        minutes, seconds = divmod(remainder, 60)
        return f"{hours}:{minutes:02}:{seconds:02}"
    return value


def calc_version():
    version = subprocess.run(["soffice", "--version"], check=True, timeout=30, capture_output=True, text=True).stdout
    installed = re.search(r"LibreOffice\s+(\d+)\.(\d+)", version)
    if not installed:
        raise SystemExit("Could not read the LibreOffice version.")
    return tuple(map(int, installed.groups()))


def calc_values(source, planned, scratch, version):
    # Export every sheet as a separate UTF-8 CSV using calculated values, not formulas.
    subprocess.run(
        [
            "soffice",
            f"-env:UserInstallation={(scratch / 'profile').as_uri()}",
            "--headless",
            "--convert-to",
            "csv:Text - txt - csv (StarCalc):44,34,76,1,,0,false,true,false,false,false,-1",
            "--outdir",
            str(scratch),
            str(source),
        ],
        check=True,
        timeout=120,
        capture_output=True,
    )
    differences = []
    stored_only = 0
    for sheet, cells in planned.items():
        export = scratch / f"{source.stem}-{sheet}.csv"
        if not export.is_file() and len(planned) == 1:
            export = scratch / f"{source.stem}.csv"
        if not export.is_file():
            differences.append(f"no CSV for {sheet!r}")
            continue
        with export.open(encoding="utf-8-sig", newline="") as handle:
            rows = list(csv.reader(handle))
        for address, (_, expected, *minimum) in cells.items():
            # XLOOKUP first shipped in Calc 24.8. The openpyxl check always
            # checks the formula, even when this version can't calculate it.
            if minimum and version < tuple(minimum[0]):
                stored_only += 1
                continue
            row, col = coordinate_to_tuple(address)
            actual = rows[row - 1][col - 1] if row <= len(rows) and col <= len(rows[row - 1]) else ""
            if not matches_csv(actual, expected):
                differences.append(f"{sheet}!{address}: {actual!r}, expected {expected!r}")
    return differences, stored_only


def matches_csv(actual, expected):
    if expected is None:
        return actual == ""
    if isinstance(expected, bool):
        return actual.casefold() == str(expected).casefold()
    if isinstance(expected, (int, float)):
        try:
            return Decimal(actual) == Decimal(str(expected))
        except InvalidOperation:
            return False
    return actual == expected


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("folder", type=Path, help="folder holding expected.json and the edited workbooks")
    folder = parser.parse_args().folder.resolve()
    planned = json.loads((folder / "expected.json").read_text(encoding="utf-8"))
    if not planned:
        raise SystemExit("No workbooks to check.")
    version = calc_version()
    failures = []
    print("File | openpyxl values and formulas | LibreOffice calculated CSV", flush=True)
    print("--- | --- | ---", flush=True)
    for filename, cells in planned.items():
        source = folder / filename
        direct = openpyxl_values(source, cells)
        with tempfile.TemporaryDirectory(prefix="excel-edit-interop-", dir=folder) as temp:
            calc, stored_only = calc_values(source, cells, Path(temp), version)
        calc_status = "DIFFERS" if calc else "matches"
        if stored_only:
            calc_status += f" ({stored_only} checked as a stored formula only)"
        print(f"{filename} | {'DIFFERS' if direct else 'matches'} | {calc_status}", flush=True)
        failures.extend(f"{filename} ({reader}): {message}" for reader, results in (("openpyxl", direct), ("LibreOffice", calc)) for message in results)
    if failures:
        raise SystemExit("\n".join(failures))


if __name__ == "__main__":
    main()

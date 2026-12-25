"""Check the installed final interface with real Pyright, without editor tests."""

from collections import Counter
import json
from pathlib import Path
import subprocess
import sys
from typing import Any

import sqlaero
import pytest


# One-based source lines, including multiple independent rules on a line.
RULE_LINES = {
    "feature_config": {
        "reportUnknownMemberType": (7, 8, 36, 37, 38, 39),
        "reportAttributeAccessIssue": (7, 8, 9, 10, 11, 14, 23, 27, 28, 29, 30, 36, 37, 38, 39, 40),
        "reportArgumentType": (12, 13, 15, 17, 18, 19, 20, 25, 41, 46),
        "reportCallIssue": (16, 21, 22, 24, 31, 32, 34, 35, 42, 43, 44, 45),
        "reportGeneralTypeIssues": (49,),
    },
    "feature_cursor": {
        "reportCallIssue": (11, 12, 13, 14, 15, 16, 17, 18, 22, 24, 25, 34, 36, 37, 38, 39),
        "reportArgumentType": (11, 12, 13, 14, 15, 16, 17, 21, 23, 26, 27, 28, 35),
        "reportAssignmentType": (19, 20),
        "reportUnknownMemberType": (29, 30),
        "reportAttributeAccessIssue": (29, 30, 31, 32, 33),
        "reportGeneralTypeIssues": (42, 46, 50, 54),
    },
}


@pytest.mark.parametrize(("stem", "diagnostic_count"), [("feature_config", 45), ("feature_cursor", 42)])
def test_installed_final_types_match_the_contract(
    tmp_path: Path, stem: str, diagnostic_count: int,
) -> None:
    samples = Path(__file__).with_name("typechecking")
    positive = tmp_path / f"{stem}_positive.py"
    positive.write_text((samples / positive.name).read_text())
    # Negative fixtures are text so the repository-wide strict Pyright gate
    # does not treat deliberately invalid consumers as production source.
    negative = tmp_path / f"{stem}_negative.py"
    negative.write_text((samples / f"{stem}_negative.py.txt").read_text())
    expected = {index for index, line in enumerate(negative.read_text().splitlines()) if "# error:" in line}
    configuration = tmp_path / "pyrightconfig.json"
    configuration.write_text(json.dumps({
        "include": [positive.name, negative.name],
        "extraPaths": [str(Path(sqlaero.__file__).parent.parent)],
        "typeCheckingMode": "strict", "pythonVersion": f"{sys.version_info.major}.{sys.version_info.minor}",
    }))
    result = subprocess.run(
        ["pyright", "--outputjson", "--pythonpath", sys.executable, "--project", str(configuration)],
        text=True, capture_output=True, timeout=30, check=False,
    )
    report: dict[str, Any] = json.loads(result.stdout)
    errors = [entry for entry in report["generalDiagnostics"] if entry["severity"] == "error"]
    assert result.returncode == 1 and len(errors) == diagnostic_count, result.stdout + result.stderr
    assert all(Path(entry["file"]).name == negative.name for entry in errors), result.stdout
    assert {entry["range"]["start"]["line"] for entry in errors} == expected, result.stdout
    expected_rules = Counter((line, rule) for rule, lines in RULE_LINES[stem].items() for line in lines)
    actual_rules = Counter((entry["range"]["start"]["line"] + 1, entry["rule"]) for entry in errors)
    assert actual_rules == expected_rules, result.stdout
    assert report["summary"]["warningCount"] == 0, result.stdout

"""Check the shipped User Guides against the app's F1 help topics.
Usage: python3 tools/check-help-topics.py
Fails when a guide repeats an {#anchor}, when the English guide is
missing an F1-mapped topic, when a translated guide is missing one
of the topics whose translated section ships (the personal-tools
pair), or when a guide carries an untranslated placeholder marker.
Sections a translation has not reached yet may be left out (the
guide's own translator notes promise F1 then opens the English
section), so only the restored topics are required everywhere.
Reads only committed files; never writes.
"""
import re
from pathlib import Path
import sys

ROOT = Path(__file__).resolve().parents[1]
GUIDES = ROOT / "docs" / "help"
MAIN_RS = ROOT / "crates" / "iptv-app" / "src" / "main.rs"
RESTORED_TOPICS = ("personal-tools", "saved-programme-searches")
PLACEHOLDER_RE = re.compile(r"(TODO|FIXME|XXX|PLACEHOLDER)")


def f1_topics() -> set:
    source = MAIN_RS.read_text(encoding="utf-8")
    topics = set(re.findall(r'bind_f1_help\([^)]*?,\s*"([a-z0-9-]+)"', source))
    start = source.index("fn menu_item_topic")
    body = source[start:source.index("\nfn ", start + 1)]
    topics |= set(re.findall(r'=>\s*(?:\{\s*)?"([a-z0-9-]+)"', body))
    return topics


def main() -> int:
    topics = f1_topics()
    failures = []
    for guide in sorted(GUIDES.glob("*.md")):
        text = guide.read_text(encoding="utf-8")
        anchors = re.findall(r"\{#([a-z0-9-]+)\}", text)
        for anchor in sorted({a for a in anchors if anchors.count(a) > 1}):
            failures.append(f"{guide.name}: duplicate anchor {{#{anchor}}}")
        # Case-sensitive on purpose: TODO is a placeholder in
        # English and an ordinary word in Spanish and Portuguese.
        for marker in sorted(set(PLACEHOLDER_RE.findall(text))):
            failures.append(f"{guide.name}: untranslated placeholder marker {marker!r}")
        if "lorem ipsum" in text.lower():
            failures.append(f"{guide.name}: untranslated placeholder marker lorem ipsum")
        required = topics if guide.name == "en.md" else set(RESTORED_TOPICS)
        for topic in sorted(required):
            if anchors.count(topic) != 1:
                failures.append(f"{guide.name}: F1 topic {{#{topic}}} missing or repeated")
    if failures:
        print("\n".join(failures), file=sys.stderr)
        return 1
    print(f"help topics ok: {len(topics)} F1 topics, {len(list(GUIDES.glob('*.md')))} guides")
    return 0


if __name__ == "__main__":
    sys.exit(main())

#!/usr/bin/env python3
"""Собирает переводимые строки ZeroDB и обновляет .po-файлы.

Источники:
  * crates/app-slint/ui/*.slint — @tr("…"), @tr("контекст" => "…"), @tr("{n} трек" | "{n} треков" % n)
  * crates/{app-slint,core,core-model}/src/**/*.rs — tr("…") и trn(n, "{n} трек", "{n} трека", "{n} треков")

Файлы:
  * translations/en/LC_MESSAGES/app-slint.po — английский: все строки; существующие переводы сохраняются.
  * translations/ru/LC_MESSAGES/app-slint.po — русский: только формы множественного числа
    (в исходнике Slint две формы, русской нужна третья — «2 трека»).

Запуск: python tools/i18n_extract.py [--check]   (--check: код 1, если есть строки без перевода)
"""
import os
import re
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
APP = os.path.join(ROOT, "crates", "app-slint")
TR_DIR = os.path.join(APP, "translations")
DOMAIN = "app-slint"

S = r'"((?:[^"\\]|\\.)*)"'
SLINT_TR = re.compile(r"@tr\(\s*(?:" + S + r"\s*=>\s*)?" + S + r"(?:\s*\|\s*" + S + r"\s*%)?")
RS_TR = re.compile(r"(?<![\w:])trf?\(\s*" + S + r"\s*[,)]")
RS_TRN = re.compile(r"(?<![\w:])trn\([^,]+,\s*" + S + r"\s*,\s*" + S + r"\s*,\s*" + S + r"\s*\)", re.S)


def slint_unescape(s):
    return s.replace('\\"', '"').replace("\\n", "\n").replace("\\\\", "\\")


def rs_unescape(s):
    return s.replace('\\"', '"').replace("\\n", "\n").replace("\\\\", "\\")


def po_escape(s):
    return s.replace("\\", "\\\\").replace('"', '\\"').replace("\n", "\\n")


def collect():
    """Возвращает словарь msgid -> {ctx, plural, few, refs}."""
    found = {}

    def add(msgid, ref, ctx="", plural=None, few=None):
        e = found.setdefault((ctx, msgid), {"ctx": ctx, "id": msgid, "plural": plural, "few": few, "refs": []})
        if plural and not e["plural"]:
            e["plural"] = plural
        if few and not e["few"]:
            e["few"] = few
        e["refs"].append(ref)

    ui = os.path.join(APP, "ui")
    for name in sorted(os.listdir(ui)):
        if not name.endswith(".slint"):
            continue
        path = os.path.join(ui, name)
        text = open(path, encoding="utf-8").read()
        for m in SLINT_TR.finditer(text):
            line = text.count("\n", 0, m.start()) + 1
            ctx, one, many = m.group(1), m.group(2), m.group(3)
            add(slint_unescape(one), f"ui/{name}:{line}", slint_unescape(ctx or ""),
                slint_unescape(many) if many is not None else None)

    crates = os.path.join(ROOT, "crates")
    for src in [os.path.join(APP, "src"), os.path.join(crates, "core", "src"), os.path.join(crates, "core-model", "src")]:
      for dirpath, _, files in os.walk(src):
        for name in sorted(files):
            if not name.endswith(".rs") or name == "i18n.rs":
                continue
            path = os.path.join(dirpath, name)
            rel = os.path.relpath(path, crates).replace("\\", "/")
            text = open(path, encoding="utf-8").read()
            for m in RS_TR.finditer(text):
                line = text.count("\n", 0, m.start()) + 1
                add(rs_unescape(m.group(1)), f"{rel}:{line}")
            for m in RS_TRN.finditer(text):
                line = text.count("\n", 0, m.start()) + 1
                add(rs_unescape(m.group(1)), f"{rel}:{line}", plural=rs_unescape(m.group(3)), few=rs_unescape(m.group(2)))
    return found


def parse_po(path):
    """Существующие записи: (ctx, msgid) -> {plural, strs, flags}."""
    entries = {}
    if not os.path.exists(path):
        return entries
    cur = {"ctx": "", "id": None, "plural": None, "strs": {}, "flags": ""}
    field = None

    def unq(v):
        v = v.strip()
        if v.startswith('"') and v.endswith('"'):
            v = v[1:-1]
        out, i = [], 0
        while i < len(v):
            c = v[i]
            if c == "\\" and i + 1 < len(v):
                n = v[i + 1]
                out.append({"n": "\n", "t": "\t"}.get(n, n))
                i += 2
            else:
                out.append(c)
                i += 1
        return "".join(out)

    def flush():
        nonlocal cur
        if cur["id"]:
            entries[(cur["ctx"], cur["id"])] = cur
        cur = {"ctx": "", "id": None, "plural": None, "strs": {}, "flags": ""}

    for raw in open(path, encoding="utf-8"):
        line = raw.strip()
        if not line:
            continue
        if line.startswith("#,"):
            if cur["id"] is not None:
                flush()
            cur["flags"] = line
            continue
        if line.startswith("#"):
            continue
        if line.startswith("msgctxt "):
            if cur["id"] is not None:
                flush()
            cur["ctx"] = unq(line[8:])
            field = "ctx"
        elif line.startswith("msgid_plural "):
            cur["plural"] = unq(line[13:])
            field = "plural"
        elif line.startswith("msgid "):
            if cur["id"] is not None:
                flush()
            cur["id"] = unq(line[6:])
            field = "id"
        elif line.startswith("msgstr"):
            m = re.match(r"msgstr(?:\[(\d+)\])?\s+(.*)", line)
            idx = int(m.group(1) or 0)
            cur["strs"][idx] = unq(m.group(2))
            field = ("str", idx)
        elif line.startswith('"'):
            v = unq(line)
            if field == "id":
                cur["id"] += v
            elif field == "plural":
                cur["plural"] += v
            elif field == "ctx":
                cur["ctx"] += v
            elif isinstance(field, tuple):
                cur["strs"][field[1]] += v
    flush()
    return entries


def write_po(path, header, items):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    out = ['msgid ""', 'msgstr ""']
    for h in header:
        out.append(f'"{h}\\n"')
    out.append("")
    for it in items:
        for ref in it["refs"][:3]:
            out.append(f"#: {ref}")
        if it.get("flags"):
            out.append(it["flags"])
        if it["ctx"]:
            out.append(f'msgctxt "{po_escape(it["ctx"])}"')
        out.append(f'msgid "{po_escape(it["id"])}"')
        if it.get("plural") is not None:
            out.append(f'msgid_plural "{po_escape(it["plural"])}"')
            for i, s in enumerate(it["strs"]):
                out.append(f'msgstr[{i}] "{po_escape(s)}"')
        else:
            out.append(f'msgstr "{po_escape(it["strs"][0])}"')
        out.append("")
    with open(path, "w", encoding="utf-8", newline="\n") as f:
        f.write("\n".join(out))


def main():
    found = collect()
    keys = sorted(found, key=lambda k: (found[k]["refs"][0], k))

    # Английский.
    en_path = os.path.join(TR_DIR, "en", "LC_MESSAGES", f"{DOMAIN}.po")
    old = parse_po(en_path)
    en_items, missing = [], []
    for k in keys:
        e = found[k]
        prev = old.get(k)
        if e["plural"] is not None:
            strs = [prev["strs"].get(0, ""), prev["strs"].get(1, "")] if prev else ["", ""]
        else:
            strs = [prev["strs"].get(0, "")] if prev else [""]
        if not all(strs):
            missing.append(e["id"])
        en_items.append({**e, "strs": strs, "flags": ""})
    write_po(en_path, ["Content-Type: text/plain; charset=UTF-8", "Language: en",
                       "Plural-Forms: nplurals=2; plural=(n != 1);"], en_items)

    # Русский: только множественное число.
    ru_path = os.path.join(TR_DIR, "ru", "LC_MESSAGES", f"{DOMAIN}.po")
    old_ru = parse_po(ru_path)
    ru_items, ru_fuzzy = [], []
    for k in keys:
        e = found[k]
        if e["plural"] is None:
            continue
        prev = old_ru.get(k)
        if prev and prev["strs"].get(1) and "fuzzy" not in prev["flags"]:
            strs = [prev["strs"].get(0) or e["id"], prev["strs"][1], prev["strs"].get(2) or e["plural"]]
            flags = ""
        elif e["few"]:
            strs, flags = [e["id"], e["few"], e["plural"]], ""
        else:
            few = prev["strs"].get(1) if prev else ""
            strs, flags = [e["id"], few or e["plural"], e["plural"]], "#, fuzzy"
            ru_fuzzy.append(e["id"])
        ru_items.append({**e, "strs": strs, "flags": flags})
    if not ru_items:
        # Slint требует хотя бы один каталог на язык; пустой файл с заголовком допустим.
        pass
    write_po(ru_path, ["Content-Type: text/plain; charset=UTF-8", "Language: ru",
                       "Plural-Forms: nplurals=3; plural=(n%10==1 && n%100!=11 ? 0 : n%10>=2 && n%10<=4 && (n%100<10 || n%100>=20) ? 1 : 2);"],
             ru_items)

    print(f"строк: {len(found)}, без английского перевода: {len(missing)}, русских форм без «2 трека»: {len(ru_fuzzy)}")
    for s in ru_fuzzy[:50]:
        print("  ru few?", s)
    if "--check" in sys.argv and (missing or ru_fuzzy):
        for s in missing[:50]:
            print("  en?", s.replace("\n", "\\n"))
        sys.exit(1)


if __name__ == "__main__":
    main()

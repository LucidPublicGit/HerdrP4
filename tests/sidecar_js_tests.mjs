import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import vm from "node:vm";
import { fileURLToPath } from "node:url";

import {
  cleanLine,
  parseHunkHeader,
  computeWordDiff,
  detectLanguage,
  tokenizeCode,
  mergeSpans,
  buildUnifiedRows,
  buildSplitRows,
  buildSplitRowsFromUnified,
  diffWidth,
  splitDiffWidth,
  palette,
  statRatio,
} from "../herdr-mod/mods/perforce-sidecar/diff-engine.js";
import * as Recent from "../herdr-mod/mods/perforce-sidecar/recent.js";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const MOD_DIR = path.resolve(__dirname, "../herdr-mod/mods/perforce-sidecar");
const UI_DIR = path.resolve(__dirname, "../src/ui");

function contrastRatio(hexA, hexB) {
  const l1 = hexToRelativeLuminance(hexA);
  const l2 = hexToRelativeLuminance(hexB);
  const hi = Math.max(l1, l2);
  const lo = Math.min(l1, l2);
  return (hi + 0.05) / (lo + 0.05);
}

function hexToRelativeLuminance(hex) {
  assert.match(hex, /^#[0-9a-f]{6}$/i, `expected 6-digit hex color, got ${hex}`);
  const toLinear = (c) => {
    const s = c / 255;
    return s <= 0.03928 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4;
  };
  const r = toLinear(parseInt(hex.slice(1, 3), 16));
  const g = toLinear(parseInt(hex.slice(3, 5), 16));
  const b = toLinear(parseInt(hex.slice(5, 7), 16));
  return 0.2126 * r + 0.7152 * g + 0.0722 * b;
}

function extractBraceBlock(source, signatureRegex, label) {
  const match = signatureRegex.exec(source);
  assert.ok(match, `expected to find ${label}`);
  const openIdx = source.indexOf("{", match.index + match[0].length - 1);
  assert.ok(openIdx >= 0, `expected opening brace for ${label}`);

  let depth = 0;
  let inSingle = false;
  let inDouble = false;
  let inTemplate = false;
  let inLineComment = false;
  let inBlockComment = false;

  for (let i = openIdx; i < source.length; i++) {
    const ch = source[i];
    const next = source[i + 1];

    if (inLineComment) {
      if (ch === "\n") inLineComment = false;
      continue;
    }
    if (inBlockComment) {
      if (ch === "*" && next === "/") {
        inBlockComment = false;
        i++;
      }
      continue;
    }
    if (inSingle) {
      if (ch === "\\") { i++; continue; }
      if (ch === "'") inSingle = false;
      continue;
    }
    if (inDouble) {
      if (ch === "\\") { i++; continue; }
      if (ch === '"') inDouble = false;
      continue;
    }
    if (inTemplate) {
      if (ch === "\\") { i++; continue; }
      if (ch === "`") inTemplate = false;
      continue;
    }

    if (ch === "/" && next === "/") {
      inLineComment = true;
      i++;
      continue;
    }
    if (ch === "/" && next === "*") {
      inBlockComment = true;
      i++;
      continue;
    }
    if (ch === "'") { inSingle = true; continue; }
    if (ch === '"') { inDouble = true; continue; }
    if (ch === "`") { inTemplate = true; continue; }

    if (ch === "{") depth++;
    else if (ch === "}") {
      depth--;
      if (depth === 0) return source.slice(openIdx, i + 1);
    }
  }
  assert.fail(`unterminated brace block for ${label}`);
}

/* -------------------------------------------------------------------------- */
/* 1. cleanLine                                                               */
/* -------------------------------------------------------------------------- */

test("cleanLine expands tabs to 4 spaces, truncates >4000 chars, and handles nullish safely", () => {
  assert.equal(cleanLine(""), "");
  assert.equal(cleanLine(null), "");
  assert.equal(cleanLine(undefined), "");
  assert.equal(cleanLine(42), "42");
  assert.equal(cleanLine("\tint x = 1;\t// ok"), "    int x = 1;    // ok");

  const exactLimit = "a".repeat(4000);
  assert.equal(cleanLine(exactLimit), exactLimit);

  const overLimit = "x".repeat(4001);
  const truncated = cleanLine(overLimit);
  assert.equal(truncated, "x".repeat(4000) + "… (line truncated)");

  // Tabs expand before length check: 1001 tabs -> 4004 spaces -> truncated
  const tabOverflow = cleanLine("\t".repeat(1001));
  assert.equal(tabOverflow, " ".repeat(4000) + "… (line truncated)");
});

/* -------------------------------------------------------------------------- */
/* 2. parseHunkHeader                                                         */
/* -------------------------------------------------------------------------- */

test("parseHunkHeader extracts ranges, context, implicit counts, and clean labels", () => {
  const full = parseHunkHeader("@@ -12,7 +12,11 @@ void UPlayerCharacter::Tick(float dt)");
  assert.deepEqual(full, {
    oldStart: 12,
    oldCount: 7,
    newStart: 12,
    newCount: 11,
    context: "void UPlayerCharacter::Tick(float dt)",
    raw: "@@ -12,7 +12,11 @@ void UPlayerCharacter::Tick(float dt)",
    label: "Lines 12–22",
  });

  // Implicit count=1 when omitted
  const single = parseHunkHeader("@@ -5 +5 @@");
  assert.deepEqual(single, {
    oldStart: 5,
    oldCount: 1,
    newStart: 5,
    newCount: 1,
    context: "",
    raw: "@@ -5 +5 @@",
    label: "Line 5",
  });

  // Pure deletion hunk (newCount === 0) labels from old range
  const delMulti = parseHunkHeader("@@ -10,3 +9,0 @@ removed block");
  assert.equal(delMulti.oldStart, 10);
  assert.equal(delMulti.oldCount, 3);
  assert.equal(delMulti.newStart, 9);
  assert.equal(delMulti.newCount, 0);
  assert.equal(delMulti.context, "removed block");
  assert.equal(delMulti.label, "Lines 10–12");

  const delSingle = parseHunkHeader("@@ -8,1 +7,0 @@");
  assert.equal(delSingle.label, "Line 8");

  // Pure addition hunk (oldCount === 0) labels from new range
  const addOnly = parseHunkHeader("@@ -0,0 +1,4 @@");
  assert.equal(addOnly.oldStart, 0);
  assert.equal(addOnly.oldCount, 0);
  assert.equal(addOnly.newStart, 1);
  assert.equal(addOnly.newCount, 4);
  assert.equal(addOnly.label, "Lines 1–4");

  // Invalid / non-hunk inputs return null
  assert.equal(parseHunkHeader("not a hunk"), null);
  assert.equal(parseHunkHeader(""), null);
  assert.equal(parseHunkHeader(null), null);
});

/* -------------------------------------------------------------------------- */
/* 3. computeWordDiff                                                         */
/* -------------------------------------------------------------------------- */

test("computeWordDiff isolates changed tokens, merges adjacent spans, and preserves verbatim text", () => {
  const oldLine = "    int oldVal = 10; // initial";
  const newLine = "    int newVal = 20; // initial";
  const { oldSpans, newSpans } = computeWordDiff(oldLine, newLine);

  assert.equal(oldSpans.map((s) => s.text).join(""), oldLine);
  assert.equal(newSpans.map((s) => s.text).join(""), newLine);

  // Verify exact changed tokens isolated cleanly
  assert.deepEqual(
    oldSpans.filter((s) => s.changed).map((s) => s.text),
    ["oldVal", "10"]
  );
  assert.deepEqual(
    newSpans.filter((s) => s.changed).map((s) => s.text),
    ["newVal", "20"]
  );

  // Verify adjacent spans with identical changed flag are merged
  for (const list of [oldSpans, newSpans]) {
    for (let i = 1; i < list.length; i++) {
      assert.notEqual(list[i].changed, list[i - 1].changed);
    }
  }

  // Identical lines -> single unchanged span
  const same = computeWordDiff("const x = 1;", "const x = 1;");
  assert.deepEqual(same.oldSpans, [{ text: "const x = 1;", changed: false }]);
  assert.deepEqual(same.newSpans, [{ text: "const x = 1;", changed: false }]);

  // Empty edge cases
  assert.deepEqual(computeWordDiff("", "added"), {
    oldSpans: [],
    newSpans: [{ text: "added", changed: true }],
  });
  assert.deepEqual(computeWordDiff("removed", ""), {
    oldSpans: [{ text: "removed", changed: true }],
    newSpans: [],
  });
  assert.deepEqual(computeWordDiff("", ""), { oldSpans: [], newSpans: [] });
});

test("computeWordDiff enforces >400-char and LCS product guardrails without hanging or throwing", () => {
  const longA = "prefix_" + "a".repeat(410) + "_end";
  const longB = "prefix_" + "b".repeat(410) + "_end";
  const longRes = computeWordDiff(longA, longB);
  assert.deepEqual(longRes.oldSpans, [{ text: longA, changed: true }]);
  assert.deepEqual(longRes.newSpans, [{ text: longB, changed: true }]);

  // Product guardrail (m * n > 60_000) within 400 chars: ~300 single-char tokens each -> 90_000 > 60_000
  const denseA = "+".repeat(300);
  const denseB = "-".repeat(300);
  const denseRes = computeWordDiff(denseA, denseB);
  assert.equal(denseRes.oldSpans.map((s) => s.text).join(""), denseA);
  assert.equal(denseRes.newSpans.map((s) => s.text).join(""), denseB);
  assert.deepEqual(denseRes.oldSpans, [{ text: denseA, changed: true }]);
  assert.deepEqual(denseRes.newSpans, [{ text: denseB, changed: true }]);
});

/* -------------------------------------------------------------------------- */
/* 4. detectLanguage & tokenizeCode                                           */
/* -------------------------------------------------------------------------- */

test("detectLanguage maps extensions and depot revision suffixes accurately", () => {
  const cases = [
    ["//Game/main/Source/Player/Hero.cpp#4", "cpp"],
    ["Source/Player/Hero.h", "cpp"],
    ["Shaders/Bloom.hlsl@12", "cpp"],
    ["Scripts/Tool.cs", "cpp"],
    ["src/ui/mod.rs", "rust"],
    ["herdr-mod/mods/perforce-sidecar/diff-engine.js", "js"],
    ["tests/sidecar_js_tests.mjs", "js"],
    ["web/App.tsx", "js"],
    ["tools/cook.py", "python"],
    ["herdr-mod/mods/perforce-sidecar/mod.json", "json"],
    ["Config/DefaultEngine.ini", "config"],
    ["Cargo.toml", "config"],
    ["ci/pipeline.yaml", "config"],
    ["scripts/deploy.sh", "shell"],
    ["scripts/setup.ps1", "shell"],
    ["README", "plain"],
    [".gitignore", "plain"],
    ["Content/Maps/Arena.umap", "plain"],
    ["", "plain"],
    [null, "plain"],
  ];
  for (const [filePath, expected] of cases) {
    assert.equal(detectLanguage(filePath), expected, `detectLanguage(${String(filePath)})`);
  }
});

test("tokenizeCode highlights every supported language and round-trips verbatim text", () => {
  const samples = [
    {
      lang: "cpp",
      lines: [
        "#include <vector>",
        'UCLASS(BlueprintType) class UHero : public ACharacter {',
        '    UPROPERTY(EditAnywhere) TArray<FString> Tags = {"dash\\""}; // 0x10f + 3.5e-2f',
        "    /* block comment */ auto ok = ComputeSpeed(42u);",
      ],
      expectTokens: [
        ["#include", "pre"],
        ["<vector>", "str"],
        ["UCLASS", "pre"],
        ["UPROPERTY", "pre"],
        ["TArray", "type"],
        ["FString", "type"],
        ["class", "kw"],
        ["ComputeSpeed", "fn"],
        ["42u", "num"],
        ["// 0x10f + 3.5e-2f", "cmt"],
        ["/* block comment */", "cmt"],
      ],
    },
    {
      lang: "rust",
      lines: [
        "#[derive(Debug, Clone)]",
        "pub fn parse<'a>(input: &'a str) -> Result<Vec<u8>, String> {",
        "    let ch = '\\n'; println!(\"hi\"); // ok",
      ],
      expectTokens: [
        ["#[derive(Debug, Clone)]", "pre"],
        ["pub", "kw"],
        ["fn", "kw"],
        ["'a", "pre"],
        ["str", "type"],
        ["Result", "type"],
        ["Vec", "type"],
        ["'\\n'", "str"],
        ["println!", "pre"],
        ["// ok", "cmt"],
      ],
    },
    {
      lang: "js",
      lines: [
        "export async function fetchTree(target) {",
        "  const url = `ws://${target}`; // template",
        "  return Promise.resolve(123);",
      ],
      expectTokens: [
        ["export", "kw"],
        ["async", "kw"],
        ["function", "kw"],
        ["fetchTree", "fn"],
        ["`ws://${target}`", "str"],
        ["Promise", "type"],
        ["123", "num"],
        ["// template", "cmt"],
      ],
    },
    {
      lang: "python",
      lines: [
        "@dataclass",
        "def cook_assets(paths: List[str]) -> Optional[int]:",
        "    return None # done",
      ],
      expectTokens: [
        ["@dataclass", "pre"],
        ["def", "kw"],
        ["cook_assets", "fn"],
        ["List", "type"],
        ["Optional", "type"],
        ["None", "kw"],
        ["# done", "cmt"],
      ],
    },
    {
      lang: "json",
      lines: ['{ "title": "Perforce Sidecar", "enabled": true, "count": 42, "meta": null }'],
      expectTokens: [
        ['"title"', "kw"],
        ['"Perforce Sidecar"', "str"],
        ["true", "kw"],
        ["42", "num"],
        ["null", "kw"],
      ],
    },
    {
      lang: "config",
      lines: [
        "[/Script/Engine.RendererSettings]",
        "r.Nanite = true ; enable nanite",
        "max-retries = 3 # fallback",
      ],
      expectTokens: [
        ["[/Script/Engine.RendererSettings]", "pre"],
        ["true", "kw"],
        ["; enable nanite", "cmt"],
        ["max-retries", "kw"],
        ["3", "num"],
        ["# fallback", "cmt"],
      ],
    },
    {
      lang: "shell",
      lines: [
        'export P4PORT="${DEFAULT_PORT}" $USER_ID # set env',
        "if [ -n \"$P4PORT\" ]; then echo 'ready'; fi",
      ],
      expectTokens: [
        ["export", "kw"],
        ["$USER_ID", "type"],
        ["# set env", "cmt"],
        ["if", "kw"],
        ["then", "kw"],
        ["'ready'", "str"],
        ["fi", "kw"],
      ],
    },
    {
      lang: "plain",
      lines: ["plain text with 123 and // slashes and 'quotes'"],
      expectTokens: [["plain text with 123 and // slashes and 'quotes'", "plain"]],
    },
  ];

  for (const sample of samples) {
    const allTokens = [];
    for (const line of sample.lines) {
      const toks = tokenizeCode(line, sample.lang);
      // Verbatim round-trip concatenation MUST hold for every line in every language
      assert.equal(
        toks.map((t) => t.text).join(""),
        line,
        `round-trip mismatch for lang=${sample.lang} line=${JSON.stringify(line)}`
      );
      allTokens.push(...toks);
    }

    for (const [text, expectedTok] of sample.expectTokens) {
      const hit = allTokens.find((t) => t.text === text && t.token === expectedTok);
      assert.ok(
        hit,
        `expected token {text:${JSON.stringify(text)}, token:${JSON.stringify(expectedTok)}} in lang=${sample.lang}; got ${JSON.stringify(allTokens)}`
      );
    }
  }

  assert.deepEqual(tokenizeCode("", "cpp"), []);
  assert.deepEqual(tokenizeCode(null, "rust"), []);
});

/* -------------------------------------------------------------------------- */
/* 5. mergeSpans                                                              */
/* -------------------------------------------------------------------------- */

test("mergeSpans intersects syntax and word-diff spans verbatim and preserves flags", () => {
  const line = "const speed = 600;";
  const syntax = tokenizeCode(line, "cpp");
  const diff = [
    { text: "const ", changed: false },
    { text: "speed = ", changed: true },
    { text: "600", changed: false },
    { text: ";", changed: true },
  ];

  const merged = mergeSpans(syntax, diff);
  assert.equal(merged.map((s) => s.text).join(""), line);

  const kwConst = merged.find((s) => s.text === "const");
  assert.deepEqual(kwConst, { text: "const", token: "kw", changed: false });

  const num600 = merged.find((s) => s.text === "600");
  assert.deepEqual(num600, { text: "600", token: "num", changed: false });

  const changedPart = merged.filter((s) => s.changed).map((s) => s.text).join("");
  assert.equal(changedPart, "speed = ;");

  // Mid-token split: syntax token "speedValue" split across unchanged + changed diff boundary
  const splitMerged = mergeSpans(
    [{ text: "speedValue", token: "fn" }],
    [
      { text: "speed", changed: false },
      { text: "Value", changed: true },
    ]
  );
  assert.deepEqual(splitMerged, [
    { text: "speed", token: "fn", changed: false },
    { text: "Value", token: "fn", changed: true },
  ]);

  // Empty diffSpans / syntaxSpans edge cases
  assert.deepEqual(mergeSpans([{ text: "fn", token: "kw" }], []), [
    { text: "fn", token: "kw", changed: false },
  ]);
  assert.deepEqual(mergeSpans([], [{ text: "abc", changed: true }]), [
    { text: "abc", token: "plain", changed: true },
  ]);
});

/* -------------------------------------------------------------------------- */
/* 6. buildUnifiedRows, buildSplitRows, diffWidth, splitDiffWidth             */
/* -------------------------------------------------------------------------- */

test("buildUnifiedRows tracks multi-hunk metadata, paired word diffs, and similarity guardrail", () => {
  const lines = [
    "@@ -10,4 +10,5 @@ void UDash::Tick(float dt)",
    " float Speed = 600.f;",
    "-float Cost = 25.f;",
    "+float Cost = 18.f;",
    "+bool bCanDash = true;",
    " }",
    "@@ -40,2 +41,2 @@ void UDash::Reset()",
    "-zzzzzzzzzzzzzzzzzzzzzzzzzzzz();",
    "+aaaaaaaaaaaaaaaaaaaaaaaaaaaa();",
    " return;",
  ];

  const built = buildUnifiedRows(lines, "//Game/main/Source/Player/Dash.cpp");
  assert.equal(built.hunkCount, 2);
  assert.deepEqual(built.hunkIndices, [0, 6]);
  assert.equal(built.added, 3);
  assert.equal(built.deleted, 2);

  // Hunk 1 & Hunk 2 metadata (1-based index and shared total)
  const h1 = built.rows[0];
  const h2 = built.rows[6];
  assert.equal(h1.kind, "@");
  assert.equal(h1.hunkIndex, 1);
  assert.equal(h1.hunkTotal, 2);
  assert.equal(h1.hunk.context, "void UDash::Tick(float dt)");
  assert.equal(h2.hunkIndex, 2);
  assert.equal(h2.hunkTotal, 2);

  // Line numbers advance cleanly
  assert.equal(built.rows[1].old, 10);
  assert.equal(built.rows[1].next, 10);
  assert.equal(built.rows[2].old, 11);
  assert.equal(built.rows[3].next, 11);
  assert.equal(built.rows[4].next, 12);
  assert.equal(built.rows[5].old, 12);
  assert.equal(built.rows[5].next, 13);

  // Every non-hunk row preserves verbatim text through segments
  for (const row of built.rows) {
    if (row.kind === "@") continue;
    assert.ok(Array.isArray(row.segments));
    assert.equal(row.segments.map((s) => s.text).join(""), row.text);
  }

  // Paired similar edit ("float Cost = 25.f;" -> "float Cost = 18.f;") produces focused intra-line highlights
  const delPaired = built.rows[2];
  const addPaired = built.rows[3];
  assert.deepEqual(
    delPaired.segments.filter((s) => s.changed).map((s) => s.text),
    ["25"]
  );
  assert.deepEqual(
    addPaired.segments.filter((s) => s.changed).map((s) => s.text),
    ["18"]
  );

  // Unpaired extra add line has no word-diff changed highlights
  assert.ok(built.rows[4].segments.every((s) => !s.changed));

  // Low-similarity pair ("zzzz...();" -> "aaaa...();") suppresses noisy micro-speckling (<15% similarity)
  const delLowSim = built.rows[7];
  const addLowSim = built.rows[8];
  assert.ok(delLowSim.segments.every((s) => !s.changed));
  assert.ok(addLowSim.segments.every((s) => !s.changed));
});

test("buildSplitRows aligns paired edits, pads uneven runs with null cells, and preserves hunks", () => {
  const lines = [
    "@@ -1,5 +1,6 @@ fn main()",
    " let a = 1;",
    "-let old1 = 10;",
    "-let old2 = 20;",
    "+let new1 = 11;",
    " let mid = 2;",
    "-let b = 3;",
    "+let b = 4;",
    "+let extra1 = 5;",
    "+let extra2 = 6;",
    "@@ -20,1 +21,2 @@ fn tail()",
    "+let pure_add = 9;",
    " return;",
  ];

  const split = buildSplitRows(lines, "src/main.rs");
  assert.equal(split.hunkCount, 2);
  assert.equal(split.added, 5);
  assert.equal(split.deleted, 3);
  assert.equal(split.rows[split.hunkIndices[0]].kind, "@");
  assert.equal(split.rows[split.hunkIndices[1]].kind, "@");

  // Context row has both left and right
  assert.equal(split.rows[1].left.lineNo, 1);
  assert.equal(split.rows[1].right.lineNo, 1);

  // Uneven delete-heavy run (2 dels, 1 add): row 2 paired, row 3 right=null
  assert.equal(split.rows[2].left.kind, "-");
  assert.equal(split.rows[2].right.kind, "+");
  assert.equal(split.rows[3].left.kind, "-");
  assert.equal(split.rows[3].right, null);

  // Uneven add-heavy run (1 del, 3 adds): row 5 paired, rows 6 & 7 left=null
  assert.equal(split.rows[5].left.kind, "-");
  assert.equal(split.rows[5].right.kind, "+");
  assert.equal(split.rows[6].left, null);
  assert.equal(split.rows[6].right.kind, "+");
  assert.equal(split.rows[7].left, null);
  assert.equal(split.rows[7].right.kind, "+");

  // Pure add run after hunk 2 pads left with null
  const afterHunk2 = split.rows[split.hunkIndices[1] + 1];
  assert.equal(afterHunk2.left, null);
  assert.equal(afterHunk2.right.kind, "+");
  assert.equal(afterHunk2.right.lineNo, 21);
});

test("diffWidth and splitDiffWidth handle empty inputs and >10,000 rows without stack overflow", () => {
  assert.equal(diffWidth([]), 300);
  assert.equal(diffWidth(null), 300);
  assert.equal(splitDiffWidth([]), 536);
  assert.equal(splitDiffWidth(null), 536);

  const bigUnified = [];
  const bigSplit = [];
  for (let i = 0; i < 15000; i++) {
    const txt = i === 12345 ? "x".repeat(200) : `line_${i}`;
    bigUnified.push({ kind: " ", text: txt });
    bigSplit.push({
      kind: "pair",
      left: { kind: "-", text: txt },
      right: { kind: "+", text: txt },
    });
  }

  const uWidth = diffWidth(bigUnified, 120);
  const sWidth = splitDiffWidth(bigSplit, 72);
  assert.equal(uWidth, Math.ceil(200 * 7.2 + 120));
  assert.equal(sWidth, Math.ceil((200 * 7.2 + 72) * 2 + 16));
});

/* -------------------------------------------------------------------------- */
/* 7. palette & statRatio                                                     */
/* -------------------------------------------------------------------------- */

test("palette returns valid hex colors with distinct add/del luminance and word-highlight washes across all 4 modes", () => {
  const requiredKeys = [
    "addBg", "delBg", "addWordBg", "delWordBg",
    "add", "del", "addGutterBg", "delGutterBg",
    "hunkBg", "hunkFg", "hunkBorder", "emptyBg",
    "synKw", "synType", "synStr", "synNum", "synCmt", "synFn", "synPre",
  ];

  const modes = [
    [true, "default"],
    [false, "default"],
    [true, "cvd"],
    [false, "cvd"],
  ];

  for (const [dark, mode] of modes) {
    const p = palette(dark, mode);
    for (const key of requiredKeys) {
      assert.match(
        p[key],
        /^#[0-9a-f]{6}$/i,
        `palette(${dark}, ${mode}).${key} must be valid hex`
      );
    }

    // Distinct addition vs. deletion foreground colors & luminance
    assert.notEqual(p.add.toLowerCase(), p.del.toLowerCase());
    const addLum = hexToRelativeLuminance(p.add);
    const delLum = hexToRelativeLuminance(p.del);
    assert.ok(
      Math.abs(addLum - delLum) > 0.005,
      `expected distinct add/del luminance in (${dark}, ${mode}): add=${addLum}, del=${delLum}`
    );

    // Word-highlight washes must be visually stronger than their row-background washes
    assert.notEqual(p.addWordBg.toLowerCase(), p.addBg.toLowerCase());
    assert.notEqual(p.delWordBg.toLowerCase(), p.delBg.toLowerCase());
    const addBgLum = hexToRelativeLuminance(p.addBg);
    const addWordLum = hexToRelativeLuminance(p.addWordBg);
    const delBgLum = hexToRelativeLuminance(p.delBg);
    const delWordLum = hexToRelativeLuminance(p.delWordBg);
    if (dark) {
      assert.ok(addWordLum > addBgLum, `dark (${mode}) addWordBg should be brighter than addBg`);
      assert.ok(delWordLum > delBgLum, `dark (${mode}) delWordBg should be brighter than delBg`);
    } else {
      assert.ok(addWordLum < addBgLum, `light (${mode}) addWordBg should be deeper than addBg`);
      assert.ok(delWordLum < delBgLum, `light (${mode}) delWordBg should be deeper than delBg`);
    }
  }

  // CVD palette differs from default palette
  assert.notEqual(palette(true, "cvd").add, palette(true, "default").add);
  assert.notEqual(palette(false, "cvd").del, palette(false, "default").del);
});

test("statRatio always sums to slot count across balanced, skewed, and empty ratios", () => {
  const cases = [
    [0, 0],
    [10, 0],
    [0, 10],
    [1, 99],
    [99, 1],
    [50, 50],
    [1, 2],
    [2, 1],
    [0, 1],
    [1, 0],
  ];

  for (const [a, d] of cases) {
    const r = statRatio(a, d, 5);
    assert.equal(
      r.addBlocks + r.delBlocks + r.neutralBlocks,
      5,
      `statRatio(${a}, ${d}, 5) must sum to 5`
    );
    assert.ok(r.addBlocks >= 0 && r.delBlocks >= 0 && r.neutralBlocks >= 0);
  }

  // Specific invariants
  assert.deepEqual(statRatio(0, 0, 5), { addBlocks: 0, delBlocks: 0, neutralBlocks: 5 });
  assert.deepEqual(statRatio(10, 0, 5), { addBlocks: 5, delBlocks: 0, neutralBlocks: 0 });
  assert.deepEqual(statRatio(0, 10, 5), { addBlocks: 0, delBlocks: 5, neutralBlocks: 0 });
  // Non-zero minority side still gets at least 1 block when total > slots
  assert.deepEqual(statRatio(1, 99, 5), { addBlocks: 1, delBlocks: 4, neutralBlocks: 0 });
  assert.deepEqual(statRatio(50, 50, 5), { addBlocks: 3, delBlocks: 2, neutralBlocks: 0 });
});

/* -------------------------------------------------------------------------- */
/* 8. Static GPUI Mod Integrity Audit                                         */
/* -------------------------------------------------------------------------- */

test("GPUI mod static audit: every referenced SVG icon exists and is valid SVG", () => {
  const jsFiles = ["panel.js", "diff.js", "px.js", "recent.js"];
  const referencedIcons = new Set();

  for (const file of jsFiles) {
    const src = fs.readFileSync(path.join(MOD_DIR, file), "utf8");

    // Direct PX.icon("name") literals
    for (const m of src.matchAll(/PX\.icon\(\s*["']([a-z0-9-]+)["']\s*\)/g)) {
      referencedIcons.add(m[1]);
    }
    // Ternary PX.icon(cond ? "a" : "b") expressions
    for (const m of src.matchAll(/PX\.icon\([^)]*\?\s*["']([a-z0-9-]+)["']\s*:\s*["']([a-z0-9-]+)["']\s*\)/g)) {
      referencedIcons.add(m[1]);
      referencedIcons.add(m[2]);
    }
    // Helper invocations that pass icon names to PX.icon(name)
    for (const m of src.matchAll(/\bmark\(\s*["']([a-z0-9-]+)["']/g)) {
      referencedIcons.add(m[1]);
    }
    for (const m of src.matchAll(/\bsegBtn\(\s*["'][^"']+["']\s*,\s*[^,]+,\s*["']([a-z0-9-]+)["']/g)) {
      referencedIcons.add(m[1]);
    }
    for (const m of src.matchAll(/\bicon:\s*["']([a-z0-9-]+)["']/g)) {
      referencedIcons.add(m[1]);
    }
    for (const m of src.matchAll(/this\.iconButton\(\s*["'][^"']+["']\s*,\s*(?:[^,]*\?\s*["']([a-z0-9-]+)["']\s*:\s*["']([a-z0-9-]+)["']|["']([a-z0-9-]+)["'])/g)) {
      if (m[1]) referencedIcons.add(m[1]);
      if (m[2]) referencedIcons.add(m[2]);
      if (m[3]) referencedIcons.add(m[3]);
    }
  }

  assert.ok(
    referencedIcons.size >= 11,
    `expected at least 11 icon references, found ${referencedIcons.size}`
  );
  assert.ok(referencedIcons.has("clock"), "expected clock.svg to be referenced and validated");

  for (const name of referencedIcons) {
    const svgPath = path.join(MOD_DIR, `${name}.svg`);
    assert.ok(fs.existsSync(svgPath), `missing icon asset: ${name}.svg`);
    const content = fs.readFileSync(svgPath, "utf8");
    assert.ok(content.includes("<svg"), `${name}.svg must contain <svg`);
    assert.ok(content.includes("</svg>"), `${name}.svg must contain </svg>`);
  }

  // Also verify every .svg file on disk in the mod folder is well-formed
  const diskSvgs = fs.readdirSync(MOD_DIR).filter((f) => f.endsWith(".svg"));
  assert.ok(diskSvgs.length > 0, "expected SVG icons in mod directory");
  for (const svgFile of diskSvgs) {
    const content = fs.readFileSync(path.join(MOD_DIR, svgFile), "utf8");
    assert.ok(content.includes("<svg") && content.includes("</svg>"), `malformed SVG: ${svgFile}`);
  }
});

test("GPUI mod static audit: zero .on_click( calls inside virtual-list row renderers", () => {
  const panelSrc = fs.readFileSync(path.join(MOD_DIR, "panel.js"), "utf8");
  const pxSrc = fs.readFileSync(path.join(MOD_DIR, "px.js"), "utf8");

  const renderers = [
    ["panel.js:wsRow", extractBraceBlock(panelSrc, /\bwsRow\s*\([^)]*\)\s*\{/, "panel.js:wsRow")],
    ["panel.js:clRow", extractBraceBlock(panelSrc, /\bclRow\s*\([^)]*\)\s*\{/, "panel.js:clRow")],
    ["panel.js:fileRow", extractBraceBlock(panelSrc, /\bfileRow\s*\([^)]*\)\s*\{/, "panel.js:fileRow")],
    ["panel.js:recentGroupRow", extractBraceBlock(panelSrc, /\brecentGroupRow\s*\([^)]*\)\s*\{/, "panel.js:recentGroupRow")],
    ["panel.js:recentFileRow", extractBraceBlock(panelSrc, /\brecentFileRow\s*\([^)]*\)\s*\{/, "panel.js:recentFileRow")],
    ["panel.js:turnRow", extractBraceBlock(panelSrc, /\bturnRow\s*\([^)]*\)\s*\{/, "panel.js:turnRow")],
    ["panel.js:renderAlertItem", extractBraceBlock(panelSrc, /\bconst\s+renderAlertItem\s*=\s*\([^)]*\)\s*=>\s*\{/, "panel.js:renderAlertItem")],
    ["panel.js:renderMenuRow", extractBraceBlock(panelSrc, /\bfunction\s+renderMenuRow\s*\([^)]*\)\s*\{/, "panel.js:renderMenuRow")],
    ["px.js:diffRow", extractBraceBlock(pxSrc, /\bexport\s+function\s+diffRow\s*\([^)]*\)\s*\{/, "px.js:diffRow")],
    ["px.js:splitDiffRow", extractBraceBlock(pxSrc, /\bexport\s+function\s+splitDiffRow\s*\([^)]*\)\s*\{/, "px.js:splitDiffRow")],
    ["px.js:renderHunkRow", extractBraceBlock(pxSrc, /\bfunction\s+renderHunkRow\s*\([^)]*\)\s*\{/, "px.js:renderHunkRow")],
    ["px.js:renderSplitCell", extractBraceBlock(pxSrc, /\bfunction\s+renderSplitCell\s*\([^)]*\)\s*\{/, "px.js:renderSplitCell")],
    ["px.js:renderCodeSegments", extractBraceBlock(pxSrc, /\bfunction\s+renderCodeSegments\s*\([^)]*\)\s*\{/, "px.js:renderCodeSegments")],
  ];

  for (const [label, body] of renderers) {
    assert.equal(
      body.includes(".on_click("),
      false,
      `${label} must not register .on_click( inside a virtual-list row renderer`
    );
  }
});

test("GPUI mod static audit: strictly read-only px commands (no mutating P4 invocations)", () => {
  const jsFiles = fs.readdirSync(MOD_DIR).filter((f) => f.endsWith(".js"));
  const allowedSubcommands = new Set(["tree", "file-diff", "review", "recent", "checkpoint"]);
  const forbiddenMutations = [
    "submit", "edit", "revert", "reopen", "shelve", "sync", "delete", "add", "obliterate", "change",
  ];

  let execCount = 0;

  for (const file of jsFiles) {
    const src = fs.readFileSync(path.join(MOD_DIR, file), "utf8");

    // Every exec(...) invocation must target "px" (never raw "p4" or shells)
    for (const m of src.matchAll(/\bexec\(\s*["']([^"']+)["']/g)) {
      execCount++;
      assert.equal(m[1], "px", `${file} must only exec "px", found "${m[1]}"`);
    }

    // Inspect every async helper that constructs args for exec("px", args, ...)
    for (const fnMatch of src.matchAll(/export\s+async\s+function\s+(\w+)\s*\([^)]*\)\s*\{/g)) {
      const fnName = fnMatch[1];
      const body = extractBraceBlock(
        src,
        new RegExp(`export\\s+async\\s+function\\s+${fnName}\\s*\\([^)]*\\)\\s*\\{`),
        `${file}:${fnName}`
      );
      if (!body.includes('exec("px"')) continue;

      const argsMatch = /const\s+args\s*=\s*\[\s*["']([a-z0-9-]+)["']/.exec(body);
      assert.ok(argsMatch, `${file}:${fnName} must declare static first px subcommand in args`);
      const subcmd = argsMatch[1];
      assert.ok(
        allowedSubcommands.has(subcmd),
        `${file}:${fnName} invokes non-allowlisted px subcommand "${subcmd}"`
      );
      assert.equal(
        forbiddenMutations.includes(subcmd),
        false,
        `${file}:${fnName} invokes forbidden mutating subcommand "${subcmd}"`
      );
    }

    // Also guard against direct inline exec("px", ["submit", ...]) patterns
    for (const mut of forbiddenMutations) {
      const inlineMutation = new RegExp(`exec\\(\\s*["']p[x4]["']\\s*,\\s*\\[\\s*["']${mut}["']`);
      assert.equal(
        inlineMutation.test(src),
        false,
        `${file} must not invoke mutating command "${mut}"`
      );
    }
  }

  assert.equal(execCount, 5, "expected exactly 5 read-only exec(\"px\", ...) call sites in px.js");
});

test("diff-engine.js palettes satisfy WCAG 2.2 AA (>= 4.5:1) across all syntax tokens and diff washes", () => {
  const syntaxKeys = ["synKw", "synType", "synStr", "synNum", "synCmt", "synFn", "synPre"];
  const washKeys = ["addBg", "delBg", "addWordBg", "delWordBg"];
  const configs = [
    [true, "default", "#d4d4d4"],
    [false, "default", "#24292f"],
    [true, "cvd", "#d4d4d4"],
    [false, "cvd", "#24292f"],
  ];

  for (const [dark, mode, defaultFg] of configs) {
    const p = palette(dark, mode);
    for (const washKey of washKeys) {
      const bg = p[washKey];
      const fgRatio = contrastRatio(defaultFg, bg);
      assert.ok(
        fgRatio >= 4.5,
        `defaultFg (${defaultFg}) on ${dark ? "dark" : "light"}/${mode} ${washKey} (${bg}) has contrast ${fgRatio.toFixed(2)} < 4.5`
      );
      for (const synKey of syntaxKeys) {
        const ratio = contrastRatio(p[synKey], bg);
        assert.ok(
          ratio >= 4.5,
          `${synKey} (${p[synKey]}) on ${dark ? "dark" : "light"}/${mode} ${washKey} (${bg}) has contrast ${ratio.toFixed(2)} < 4.5`
        );
      }
    }
  }
});

test("GPUI mod hygiene: safe localStorage wrappers, no swallowed errors, no bottom note overlay, no dead px.js exports", () => {
  const panelSrc = fs.readFileSync(path.join(MOD_DIR, "panel.js"), "utf8");
  const diffSrc = fs.readFileSync(path.join(MOD_DIR, "diff.js"), "utf8");
  const pxSrc = fs.readFileSync(path.join(MOD_DIR, "px.js"), "utf8");
  const recentSrc = fs.readFileSync(path.join(MOD_DIR, "recent.js"), "utf8");
  const mainSrc = fs.readFileSync(path.join(MOD_DIR, "main.js"), "utf8");

  for (const [name, src] of [["panel.js", panelSrc], ["diff.js", diffSrc], ["px.js", pxSrc], ["recent.js", recentSrc]]) {
    assert.equal(src.includes(".catch(() => {})"), false, `${name} must not silently swallow errors`);
    if (name === "panel.js" || name === "diff.js") {
      assert.equal(
        /\.flex_shrink\(\s*\)/.test(src),
        false,
        `${name} must pass explicit numeric factor to .flex_shrink(n)`
      );
      assert.equal(
        src.includes(".absolute().bottom(0)"),
        false,
        `${name} must not render an absolute bottom overlay over the diff viewport`
      );
    }
    // Every localStorage access must live inside a try block (storageGet/storageSet/loadPref/savePref)
    const lines = src.split("\n");
    for (let i = 0; i < lines.length; i++) {
      if (/\blocalStorage\./.test(lines[i])) {
        const windowText = lines.slice(Math.max(0, i - 3), i + 1).join("\n");
        assert.ok(
          /\btry\s*\{/.test(windowText),
          `${name}:${i + 1} has unguarded localStorage call`
        );
      }
    }
  }

  // Every exported symbol in px.js must be referenced by panel.js, diff.js, or main.js
  const consumers = `${panelSrc}\n${diffSrc}\n${mainSrc}`;
  const exports = new Set();
  for (const m of pxSrc.matchAll(/^export\s+(?:async\s+)?(?:function|const|let|var)\s+(\w+)/gm)) {
    exports.add(m[1]);
  }
  for (const m of pxSrc.matchAll(/^export\s*\{([^}]+)\}/gm)) {
    for (const part of m[1].split(",")) {
      const sym = part.trim().split(/\s+as\s+/).pop()?.trim();
      if (sym) exports.add(sym);
    }
  }
  for (const sym of exports) {
    assert.ok(
      new RegExp(`\\b${sym}\\b`).test(consumers),
      `px.js exports unused symbol "${sym}"`
    );
  }
});

function composeProductionWorkbenchScript() {
  const diffEngineSrc = fs.readFileSync(path.join(MOD_DIR, "diff-engine.js"), "utf8");
  const strippedEngine = diffEngineSrc.replace(
    /^export\s+(?=(?:async\s+)?(?:function|const|let|var)\s)/gm,
    ""
  );
  const dashJs = fs.readFileSync(path.join(UI_DIR, "dashboard.js"), "utf8");
  return `(function () {\n${strippedEngine}\n${dashJs}\npxInitWorkbench({ parseHunkHeader, computeWordDiff, detectLanguage, tokenizeCode, mergeSpans, buildUnifiedRows, buildSplitRows, statRatio });\n})();`;
}

test("HTML workbench composed script: single-source diff-engine.js, zero test hooks, zero unsafe sinks", () => {
  const dashJs = fs.readFileSync(path.join(UI_DIR, "dashboard.js"), "utf8");
  const composed = composeProductionWorkbenchScript();

  assert.doesNotThrow(() => new vm.Script(dashJs, { filename: "dashboard.js" }));
  assert.doesNotThrow(() => new vm.Script(composed, { filename: "workbench-bundle.js" }));
  assert.equal(dashJs.includes("__PX_TEST_HOOK__"), false, "production dashboard.js must contain zero test hooks");
  assert.equal(composed.includes("</script>"), false, "composed bundle must never contain </script>");
  assert.equal(/\b(innerHTML|outerHTML|insertAdjacentHTML|document\.write)\b/.test(composed), false);
  assert.equal(/https?:\/\//.test(composed), false, "composed bundle must not reference external URLs");
});

test("HTML workbench real DOM a11y & ergonomics: roving tabindex, filtered ArrowRight, scoped arrows, modal isolation, fallback hunks", () => {
  const composed = composeProductionWorkbenchScript();

  class FakeClassList {
    constructor(initial = []) { this.set = new Set(initial); }
    add(...c) { c.forEach((x) => this.set.add(x)); }
    remove(...c) { c.forEach((x) => this.set.delete(x)); }
    contains(c) { return this.set.has(c); }
    toggle(c, force) {
      const on = force === undefined ? !this.set.has(c) : Boolean(force);
      if (on) this.set.add(c); else this.set.delete(c);
      return on;
    }
  }

  let activeEl = null;
  const docListeners = new Map();

  class FakeEl {
    constructor(tag, { id = "", classes = [], attrs = {} } = {}) {
      this.tagName = tag.toUpperCase();
      this.id = id;
      this.classList = new FakeClassList(classes);
      this.attrs = { ...attrs };
      this.children = [];
      this.parentElement = null;
      this.textContent = "";
      this.value = "";
      this.scrollLeft = 0;
      this.scrollTop = 0;
      this.listeners = new Map();
    }
    appendChild(child) { child.parentElement = this; this.children.push(child); return child; }
    setAttribute(k, v) { this.attrs[k] = String(v); }
    removeAttribute(k) { delete this.attrs[k]; }
    getAttribute(k) { return k in this.attrs ? this.attrs[k] : null; }
    hasAttribute(k) { return k in this.attrs; }
    addEventListener(ev, fn) {
      if (!this.listeners.has(ev)) this.listeners.set(ev, []);
      this.listeners.get(ev).push(fn);
    }
    dispatch(ev, payload = {}) {
      const evt = {
        target: this,
        defaultPrevented: false,
        preventDefault() { this.defaultPrevented = true; },
        ...payload,
      };
      for (const fn of this.listeners.get(ev) ?? []) fn.call(this, evt);
      return evt;
    }
    focus() { activeEl = this; }
    select() {}
    blur() { if (activeEl === this) activeEl = null; }
    scrollIntoView() {}
    contains(node) {
      let cur = node;
      while (cur) {
        if (cur === this) return true;
        cur = cur.parentElement;
      }
      return false;
    }
    get nextElementSibling() {
      if (!this.parentElement) return null;
      const idx = this.parentElement.children.indexOf(this);
      return this.parentElement.children[idx + 1] ?? null;
    }
    get previousElementSibling() {
      if (!this.parentElement) return null;
      const idx = this.parentElement.children.indexOf(this);
      return idx > 0 ? this.parentElement.children[idx - 1] : null;
    }
    matches(sel) {
      if (sel === '[role="treeitem"]') return this.getAttribute("role") === "treeitem";
      if (sel === ".tree-ws") return this.classList.contains("tree-ws");
      if (sel === ".tree-cl") return this.classList.contains("tree-cl");
      if (sel === ".ws-node") return this.classList.contains("ws-node");
      if (sel === ".cl-node") return this.classList.contains("cl-node");
      if (sel === ".tree-item") return this.classList.contains("tree-item");
      if (sel === ".file-row[data-search]") return this.classList.contains("file-row") && this.hasAttribute("data-search");
      if (sel === ".hidden") return this.classList.contains("hidden");
      if (sel === ".tree-group") return this.classList.contains("tree-group");
      if (sel === ".tree-group.collapsed") return this.classList.contains("tree-group") && this.classList.contains("collapsed");
      if (sel === ".diff-hunk-block") return this.classList.contains("diff-hunk-block");
      if (sel === ".diff-hunk-block[data-hunk-idx]") return this.classList.contains("diff-hunk-block") && this.hasAttribute("data-hunk-idx");
      if (sel === ".diff-hunk-hdr") return this.classList.contains("diff-hunk-hdr");
      return false;
    }
    closest(sel) {
      let cur = this;
      while (cur) {
        if (cur.matches(sel)) return cur;
        cur = cur.parentElement;
      }
      return null;
    }
    querySelectorAll(sel) {
      const out = [];
      const walk = (n) => {
        for (const ch of n.children) {
          if (ch.matches(sel)) out.push(ch);
          walk(ch);
        }
      };
      walk(this);
      return out;
    }
    querySelector(sel) { return this.querySelectorAll(sel)[0] ?? null; }
  }

  const byId = new Map();
  const reg = (el) => { if (el.id) byId.set(el.id, el); return el; };

  const bodyEl = new FakeEl("body");
  const rootEl = new FakeEl("html");
  const searchInput = reg(new FakeEl("input", { id: "px-search" }));
  const treeEl = reg(new FakeEl("div", { id: "px-tree", attrs: { role: "tree" } }));

  const ws1 = new FakeEl("div", { classes: ["tree-ws"], attrs: { "data-role": "worker" } });
  const ws1Node = new FakeEl("div", { classes: ["tree-item", "ws-node"], attrs: { role: "treeitem", "aria-expanded": "true", tabindex: "-1" } });
  const ws1Grp = new FakeEl("div", { classes: ["tree-group"] });

  // CL1 contains alpha.cpp (will be hidden when filtering for "beta")
  const cl1 = new FakeEl("div", { classes: ["tree-cl"] });
  const cl1Node = new FakeEl("div", { classes: ["tree-item", "cl-node"], attrs: { role: "treeitem", "aria-expanded": "true", tabindex: "-1" } });
  const cl1Grp = new FakeEl("div", { classes: ["tree-group"] });
  const file1 = new FakeEl("div", { classes: ["tree-item", "file-row", "selected"], attrs: { role: "treeitem", tabindex: "0", "data-diff-key": "k1", "data-search": "alpha.cpp", "data-alert": "0" } });
  cl1Grp.appendChild(file1);
  cl1.appendChild(cl1Node);
  cl1.appendChild(cl1Grp);

  // CL2 contains beta.cpp (stays visible when filtering for "beta")
  const cl2 = new FakeEl("div", { classes: ["tree-cl"] });
  const cl2Node = new FakeEl("div", { classes: ["tree-item", "cl-node"], attrs: { role: "treeitem", "aria-expanded": "true", tabindex: "-1" } });
  const cl2Grp = new FakeEl("div", { classes: ["tree-group"] });
  const file2 = new FakeEl("div", { classes: ["tree-item", "file-row"], attrs: { role: "treeitem", tabindex: "-1", "data-diff-key": "k2", "data-search": "beta.cpp", "data-alert": "1" } });
  cl2Grp.appendChild(file2);
  cl2.appendChild(cl2Node);
  cl2.appendChild(cl2Grp);

  ws1Grp.appendChild(cl1);
  ws1Grp.appendChild(cl2);
  ws1.appendChild(ws1Node);
  ws1.appendChild(ws1Grp);
  treeEl.appendChild(ws1);

  const helpBtn = reg(new FakeEl("button", { id: "px-btn-help" }));
  const helpPop = reg(new FakeEl("div", { id: "px-shortcuts-popover", classes: ["hidden"], attrs: { role: "dialog" } }));
  const helpClose = reg(new FakeEl("button", { id: "px-pop-close" }));
  helpPop.appendChild(helpClose);

  const diffBody = reg(new FakeEl("div", { id: "px-diff-body" }));
  const hunk1 = new FakeEl("div", { classes: ["diff-hunk-block"], attrs: { "data-hunk-idx": "1" } });
  hunk1.appendChild(new FakeEl("div", { classes: ["diff-hunk-hdr"] }));
  const hunk2 = new FakeEl("div", { classes: ["diff-hunk-block"], attrs: { "data-hunk-idx": "2" } });
  hunk2.appendChild(new FakeEl("div", { classes: ["diff-hunk-hdr"] }));
  diffBody.appendChild(hunk1);
  diffBody.appendChild(hunk2);

  const hunkPos = reg(new FakeEl("span", { id: "px-hunk-pos" }));
  const diffsData = reg(new FakeEl("script", { id: "px-diffs-data" }));
  diffsData.textContent = "{}";
  const metaData = reg(new FakeEl("script", { id: "px-meta-data" }));
  metaData.textContent = "{}";

  const document = {
    documentElement: rootEl,
    body: bodyEl,
    get activeElement() { return activeEl; },
    getElementById: (id) => byId.get(id) ?? null,
    querySelector: () => null,
    querySelectorAll: () => [],
    addEventListener(ev, fn) {
      if (!docListeners.has(ev)) docListeners.set(ev, []);
      docListeners.get(ev).push(fn);
    },
    createElement: (tag) => new FakeEl(tag),
  };

  const fireDocKey = (key, target) => {
    const evt = {
      key,
      target: target ?? activeEl ?? bodyEl,
      defaultPrevented: false,
      preventDefault() { this.defaultPrevented = true; },
    };
    for (const fn of docListeners.get("keydown") ?? []) fn(evt);
    return evt;
  };

  const sandbox = {
    document,
    window: { addEventListener: () => {}, matchMedia: () => ({ matches: false }) },
    localStorage: { getItem: () => null, setItem: () => {} },
  };
  vm.runInNewContext(composed, sandbox, { filename: "workbench-bundle.js" });

  // 1. Fallback SSR hunk navigation initializes from existing .diff-hunk-block nodes
  assert.equal(hunkPos.textContent, "Hunk 1 / 2");
  fireDocKey("]", bodyEl);
  assert.equal(hunkPos.textContent, "Hunk 2 / 2");

  // 2. Filtering hides CL1 (alpha.cpp); roving tabindex recovers and ArrowRight skips hidden CL1
  searchInput.value = "beta";
  searchInput.dispatch("input");
  assert.equal(cl1.classList.contains("hidden"), true);
  assert.equal(cl2.classList.contains("hidden"), false);
  assert.equal(
    [ws1Node, cl2Node, file2].some((el) => el.getAttribute("tabindex") === "0"),
    true,
    "at least one visible treeitem must hold tabindex=0 after active item is filtered out"
  );

  ws1Node.focus();
  fireDocKey("ArrowRight", ws1Node);
  assert.equal(activeEl, cl2Node, "ArrowRight on expanded workspace must skip hidden CL1 and focus visible CL2");

  // 3. Scoped ArrowDown inside diffBody must NOT hijack focus back to tree
  diffBody.focus();
  const diffArrowEv = fireDocKey("ArrowDown", diffBody);
  assert.equal(diffArrowEv.defaultPrevented, false, "ArrowDown inside diffBody must preserve native scroll");
  assert.equal(activeEl, diffBody, "ArrowDown inside diffBody must not yank focus to tree");

  // 4. Shortcuts dialog modal isolates single-key shortcuts, traps Tab, and restores focus on Esc
  helpBtn.focus();
  helpBtn.dispatch("click");
  assert.equal(helpPop.classList.contains("hidden"), false);
  assert.equal(activeEl, helpClose, "opening shortcuts dialog must focus close button");

  fireDocKey("/", helpClose);
  assert.equal(activeEl, helpClose, "pressing / while modal is open must not move focus to search");
  fireDocKey("[", helpClose);
  assert.equal(hunkPos.textContent, "Hunk 2 / 2", "hunk shortcuts must not fire while modal is open");

  const tabInModal = fireDocKey("Tab", helpClose);
  assert.equal(tabInModal.defaultPrevented, true, "Tab must remain trapped inside open shortcuts dialog");
  assert.equal(activeEl, helpClose);

  fireDocKey("Escape", helpClose);
  assert.equal(helpPop.classList.contains("hidden"), true);
  assert.equal(activeEl, helpBtn, "closing shortcuts dialog via Esc must restore focus to trigger");
});

test("HTML workbench dashboard.css WCAG 2.2 AA contrast audit across ALL 4 modes with true double alpha compositing", () => {
  const css = fs.readFileSync(path.join(UI_DIR, "dashboard.css"), "utf8");

  // Ensure per-line split horizontal scrollbars are gone
  assert.equal(/\.split-cell\s+\.diff-code\s*\{[^}]*overflow-x\s*:\s*auto/i.test(css), false);

  const parseVars = (blockRegex) => {
    const m = blockRegex.exec(css);
    assert.ok(m, `expected CSS block matching ${blockRegex}`);
    const vars = {};
    for (const vmMatch of m[1].matchAll(/(--[a-z0-9-]+)\s*:\s*([^;]+);/gi)) {
      const key = vmMatch[1];
      const raw = vmMatch[2].trim();
      const hexM = /(#[0-9a-f]{6})\b/i.exec(raw);
      const rgbaM = /rgba\(\s*(\d+)\s*,\s*(\d+)\s*,\s*(\d+)\s*,\s*([0-9.]+)\s*\)/i.exec(raw);
      if (hexM) vars[key] = hexM[1];
      else if (rgbaM) {
        vars[key] = { r: Number(rgbaM[1]), g: Number(rgbaM[2]), b: Number(rgbaM[3]), a: Number(rgbaM[4]) };
      }
    }
    return vars;
  };

  const compositeOver = (fg, baseHex) => {
    if (typeof fg === "string") return fg;
    const br = parseInt(baseHex.slice(1, 3), 16);
    const bg = parseInt(baseHex.slice(3, 5), 16);
    const bb = parseInt(baseHex.slice(5, 7), 16);
    const mix = (c, b) => Math.round(c * fg.a + b * (1 - fg.a));
    const toHex = (v) => v.toString(16).padStart(2, "0");
    return `#${toHex(mix(fg.r, br))}${toHex(mix(fg.g, bg))}${toHex(mix(fg.b, bb))}`;
  };

  const dark = parseVars(/:root\s*\{([^}]+)\}/);
  const light = { ...dark, ...parseVars(/html\[data-theme="light"\]\s*\{([^}]+)\}/) };
  const darkCvd = { ...dark, ...parseVars(/html\[data-cvd="true"\]\s*\{([^}]+)\}/) };
  const lightCvdOverrides = parseVars(/html\[data-theme="light"\]\[data-cvd="true"\]\s*\{([^}]+)\}/);
  const lightCvd = { ...light, ...darkCvd, ...lightCvdOverrides };
  // Preserve light base surfaces/syntax not overridden by light+cvd while keeping light+cvd CVD badge tokens
  for (const k of ["--bg", "--surf-1", "--surf-2", "--surf-3", "--fg", "--fg-2", "--mut", "--wrn", "--wrn-bg", "--acc", "--acc-bg", "--acc-bg-2", "--purp", "--purp-bg", "--syn-kw", "--syn-type", "--syn-str", "--syn-num", "--syn-cmt", "--syn-fn", "--syn-pre"]) {
    if (!(k in lightCvdOverrides)) lightCvd[k] = light[k];
  }

  assert.notEqual(dark["--syn-kw"].toLowerCase(), dark["--err"].toLowerCase());
  assert.notEqual(light["--syn-kw"].toLowerCase(), light["--err"].toLowerCase());
  assert.ok(contrastRatio(light["--mut"], light["--surf-2"]) >= 4.5, "light --mut on --surf-2 must be >= 4.5:1");

  // Verify new Wave 2 CSS classes are present in dashboard.css
  for (const cls of [".ws-pill", ".f-pill", ".f-cnt", ".is-zero", ".active-chip", ".gr-item.gr-clickable", ".gr-filter-btn"]) {
    assert.ok(css.includes(cls), `expected ${cls} selector in dashboard.css`);
  }

  const synKeys = ["--fg", "--syn-kw", "--syn-type", "--syn-str", "--syn-num", "--syn-cmt", "--syn-fn", "--syn-pre"];
  for (const [label, themeVars] of [["dark", dark], ["light", light], ["dark+cvd", darkCvd], ["light+cvd", lightCvd]]) {
    const baseBg = themeVars["--bg"];
    const addRow = compositeOver(themeVars["--diff-add-bg"], baseBg);
    const delRow = compositeOver(themeVars["--diff-del-bg"], baseBg);
    // True double alpha compositing: <mark> over row wash over --bg
    const addMark2x = compositeOver(themeVars["--diff-add-mark"], addRow);
    const delMark2x = compositeOver(themeVars["--diff-del-mark"], delRow);

    for (const [surfLabel, blended] of [["addRow", addRow], ["delRow", delRow], ["addMark(2x)", addMark2x], ["delMark(2x)", delMark2x]]) {
      for (const fgKey of synKeys) {
        const ratio = contrastRatio(themeVars[fgKey], blended);
        assert.ok(
          ratio >= 4.5,
          `${label} ${fgKey} (${themeVars[fgKey]}) on ${surfLabel} (${blended}) has contrast ${ratio.toFixed(2)} < 4.5`
        );
      }
    }

    for (const [fgKey, bgKey] of [
      ["--ok", "--ok-bg"],
      ["--wrn", "--wrn-bg"],
      ["--err", "--err-bg"],
      ["--acc", "--acc-bg"],
      ["--purp", "--purp-bg"],
    ]) {
      const blended = compositeOver(themeVars[bgKey], themeVars["--surf-1"]);
      const ratio = contrastRatio(themeVars[fgKey], blended);
      assert.ok(
        ratio >= 4.5,
        `${label} badge ${fgKey} (${themeVars[fgKey]}) on blended ${bgKey} (${blended}) has contrast ${ratio.toFixed(2)} < 4.5`
      );
    }

    // Wave 2 new UI controls: active filter chips, workspace/filter pills, .f-cnt, .is-zero, clickable guardrails, alert badges on --surf-2
    const uiPairs = [
      ["active-chip / active pill", themeVars["--acc"], compositeOver(themeVars["--acc-bg"], themeVars["--surf-1"])],
      ["active-chip:hover", themeVars["--acc"], compositeOver(themeVars["--acc-bg-2"], themeVars["--surf-1"])],
      ["ws-pill default", themeVars["--fg-2"], themeVars["--surf-2"]],
      ["f-pill default", themeVars["--fg-2"], themeVars["--surf-1"]],
      ["ws-pill/f-pill .is-zero", themeVars["--mut"], themeVars["--surf-1"]],
      ["f-cnt default", themeVars["--mut"], themeVars["--surf-2"]],
      ["f-cnt active", themeVars["--acc"], themeVars["--surf-1"]],
      ["active-chip-clear", themeVars["--mut"], themeVars["--surf-1"]],
      ["link-btn / gr-filter-btn", themeVars["--acc"], themeVars["--surf-2"]],
      ["gr-item.gr-clickable fg", themeVars["--fg"], themeVars["--surf-2"]],
      ["gr-item.gr-clickable sub", themeVars["--mut"], themeVars["--surf-2"]],
      ["badge-danger on surf-2", themeVars["--err"], compositeOver(themeVars["--err-bg"], themeVars["--surf-2"])],
      ["badge-warn on surf-2", themeVars["--wrn"], compositeOver(themeVars["--wrn-bg"], themeVars["--surf-2"])],
    ];
    for (const [desc, fgHex, bgHex] of uiPairs) {
      const ratio = contrastRatio(fgHex, bgHex);
      assert.ok(
        ratio >= 4.5,
        `${label} ${desc} (${fgHex} on ${bgHex}) has contrast ${ratio.toFixed(2)} < 4.5`
      );
    }
  }
});

/* -------------------------------------------------------------------------- */
/* 9. HTML Workbench Real DOM Tests (Composable Facets, Query, Chips, Hash)   */
/* -------------------------------------------------------------------------- */

function createWorkbenchDomHarness({ initialHash = "" } = {}) {
  const composed = composeProductionWorkbenchScript();

  class FakeClassList {
    constructor(initial = []) { this.set = new Set(initial); }
    add(...c) { c.filter(Boolean).forEach((x) => this.set.add(x)); }
    remove(...c) { c.filter(Boolean).forEach((x) => this.set.delete(x)); }
    contains(c) { return this.set.has(c); }
    toggle(c, force) {
      const on = force === undefined ? !this.set.has(c) : Boolean(force);
      if (on) this.set.add(c); else this.set.delete(c);
      return on;
    }
    toString() { return [...this.set].join(" "); }
  }

  let activeEl = null;
  const docListeners = new Map();
  const winListeners = new Map();

  class FakeTextNode {
    constructor(text) {
      this.nodeType = 3;
      this.textContent = String(text ?? "");
      this.parentElement = null;
    }
  }

  class FakeFragment {
    constructor() {
      this.nodeType = 11;
      this.children = [];
    }
    appendChild(child) {
      this.children.push(child);
      return child;
    }
  }

  function matchSingleSelector(el, sel) {
    if (el.nodeType !== 1) return false;
    const s = sel.trim();
    if (!s) return false;
    if (s.includes(",")) {
      return s.split(",").some((part) => matchSingleSelector(el, part));
    }
    // Parse tag, #id, .classes, [attr] or [attr="val"]
    let rem = s;
    const tagM = /^[a-z0-9-]+/i.exec(rem);
    if (tagM) {
      if (el.tagName !== tagM[0].toUpperCase()) return false;
      rem = rem.slice(tagM[0].length);
    }
    while (rem.length > 0) {
      if (rem[0] === "#") {
        const m = /^#([a-z0-9_-]+)/i.exec(rem);
        if (!m || el.id !== m[1]) return false;
        rem = rem.slice(m[0].length);
      } else if (rem[0] === ".") {
        const m = /^\.([a-z0-9_-]+)/i.exec(rem);
        if (!m || !el.classList.contains(m[1])) return false;
        rem = rem.slice(m[0].length);
      } else if (rem[0] === "[") {
        const m = /^\[([a-z0-9_-]+)(?:=(?:"([^"]*)"|'([^']*)'|([^\]]*)))?\]/i.exec(rem);
        if (!m) return false;
        const attrName = m[1];
        const expected = m[2] ?? m[3] ?? m[4];
        if (!el.hasAttribute(attrName)) return false;
        if (expected !== undefined && el.getAttribute(attrName) !== expected) return false;
        rem = rem.slice(m[0].length);
      } else {
        return false;
      }
    }
    return true;
  }

  class FakeEl {
    constructor(tag, { id = "", classes = [], attrs = {}, text = "" } = {}) {
      this.nodeType = 1;
      this.tagName = tag.toUpperCase();
      this.id = id;
      this.classList = new FakeClassList(classes);
      this.attrs = { ...attrs };
      this.children = [];
      this.parentElement = null;
      this._text = text;
      this.value = "";
      this.title = attrs.title ?? "";
      this.type = attrs.type ?? "";
      this.href = "";
      this.scrollLeft = 0;
      this.scrollTop = 0;
      this.style = { setProperty() {} };
      this.listeners = new Map();
    }
    get className() { return this.classList.toString(); }
    set className(v) { this.classList = new FakeClassList(String(v || "").split(/\s+/).filter(Boolean)); }
    get textContent() {
      if (this.children.length === 0) return this._text;
      return this.children.map((c) => c.textContent).join("");
    }
    set textContent(v) {
      this.children = [];
      this._text = String(v ?? "");
    }
    appendChild(child) {
      if (child instanceof FakeFragment) {
        for (const ch of child.children) this.appendChild(ch);
        child.children = [];
        return child;
      }
      child.parentElement = this;
      this.children.push(child);
      return child;
    }
    removeChild(child) {
      const idx = this.children.indexOf(child);
      if (idx >= 0) {
        this.children.splice(idx, 1);
        child.parentElement = null;
      }
      return child;
    }
    cloneNode() {
      return new FakeEl(this.tagName, { classes: [...this.classList.set], attrs: { ...this.attrs }, text: this._text });
    }
    setAttribute(k, v) {
      if (k === "id") this.id = String(v);
      this.attrs[k] = String(v);
    }
    removeAttribute(k) { delete this.attrs[k]; }
    getAttribute(k) {
      if (k === "id" && this.id) return this.id;
      return k in this.attrs ? this.attrs[k] : null;
    }
    hasAttribute(k) { return k in this.attrs; }
    addEventListener(ev, fn) {
      if (!this.listeners.has(ev)) this.listeners.set(ev, []);
      this.listeners.get(ev).push(fn);
    }
    dispatch(ev, payload = {}, { bubble = true } = {}) {
      const evt = {
        target: this,
        defaultPrevented: false,
        preventDefault() { this.defaultPrevented = true; },
        ...payload,
      };
      let cur = this;
      while (cur) {
        for (const fn of cur.listeners?.get(ev) ?? []) fn.call(cur, evt);
        cur = bubble ? cur.parentElement : null;
      }
      if (bubble) {
        for (const fn of docListeners.get(ev) ?? []) fn.call(documentObj, evt);
      }
      return evt;
    }
    focus() { activeEl = this; }
    select() {}
    blur() { if (activeEl === this) activeEl = null; }
    scrollIntoView() {}
    contains(node) {
      let cur = node;
      while (cur) {
        if (cur === this) return true;
        cur = cur.parentElement;
      }
      return false;
    }
    get nextElementSibling() {
      if (!this.parentElement) return null;
      const elems = this.parentElement.children.filter((c) => c.nodeType === 1);
      const idx = elems.indexOf(this);
      return elems[idx + 1] ?? null;
    }
    get previousElementSibling() {
      if (!this.parentElement) return null;
      const elems = this.parentElement.children.filter((c) => c.nodeType === 1);
      const idx = elems.indexOf(this);
      return idx > 0 ? elems[idx - 1] : null;
    }
    matches(sel) { return matchSingleSelector(this, sel); }
    closest(sel) {
      let cur = this;
      while (cur) {
        if (cur.nodeType === 1 && cur.matches(sel)) return cur;
        cur = cur.parentElement;
      }
      return null;
    }
    querySelectorAll(sel) {
      const out = [];
      const walk = (n) => {
        for (const ch of n.children) {
          if (ch.nodeType === 1) {
            if (ch.matches(sel)) out.push(ch);
            walk(ch);
          }
        }
      };
      walk(this);
      return out;
    }
    querySelector(sel) { return this.querySelectorAll(sel)[0] ?? null; }
  }

  const byId = new Map();
  const reg = (el) => { if (el.id) byId.set(el.id, el); return el; };

  const rootEl = new FakeEl("html");
  const bodyEl = new FakeEl("body");
  rootEl.appendChild(bodyEl);

  const searchInput = reg(new FakeEl("input", { id: "px-search", attrs: { type: "search" } }));
  const searchCount = reg(new FakeEl("span", { id: "px-search-count" }));
  const searchClear = reg(new FakeEl("button", { id: "px-search-clear", classes: ["hidden"] }));
  const filterStatus = reg(new FakeEl("span", { id: "px-filter-status", attrs: { role: "status", "aria-live": "polite" } }));
  const activeChips = reg(new FakeEl("div", { id: "px-active-chips", classes: ["active-chips", "hidden"] }));

  // Workspace filter strip (#px-ws-strip)
  const wsStrip = reg(new FakeEl("div", { id: "px-ws-strip", classes: ["ws-strip"], attrs: { role: "toolbar" } }));
  const addWsPill = (val, label, active = false) => {
    const b = new FakeEl("button", {
      classes: active ? ["ws-pill", "active"] : ["ws-pill"],
      attrs: { "data-facet": "ws", "data-value": val, "aria-pressed": String(active), tabindex: active ? "0" : "-1" },
    });
    b.appendChild(new FakeEl("span", { classes: ["ws-pill-lbl"], text: label }));
    b.appendChild(new FakeEl("span", { classes: ["f-cnt"], text: "0" }));
    wsStrip.appendChild(b);
    return b;
  };
  const wsPillAll = addWsPill("all", "All", true);
  const wsPill1 = addWsPill("ws-1", "peer-alpha");
  const wsPill2 = addWsPill("ws-2", "peer-beta");
  const wsPill3 = addWsPill("ws-3", "peer-gamma");

  // Composable filter toolbar (#px-filter-toolbar)
  const filterToolbar = reg(new FakeEl("div", { id: "px-filter-toolbar", classes: ["filter-toolbar"], attrs: { role: "toolbar" } }));
  const addFacetPill = (facet, val, label, active = false) => {
    const b = new FakeEl("button", {
      classes: active ? ["f-pill", "active"] : ["f-pill"],
      attrs: { "data-facet": facet, "data-value": val, "aria-pressed": String(active), tabindex: active ? "0" : "-1" },
    });
    b.appendChild(new FakeTextNode(label + " "));
    b.appendChild(new FakeEl("span", { classes: ["f-cnt"], text: "0" }));
    filterToolbar.appendChild(b);
    return b;
  };
  const pillReset = addFacetPill("reset", "all", "All", true);
  const pillWork = addFacetPill("kind", "work", "Work");
  const pillReview = addFacetPill("kind", "review", "Review");
  const pillShelved = addFacetPill("kind", "shelved", "Shelved");
  const pillAlerts = addFacetPill("status", "alerts", "Alerts");
  const pillOverlaps = addFacetPill("status", "overlaps", "Overlaps");
  const pillOutdated = addFacetPill("status", "outdated", "Outdated");
  const pillBinary = addFacetPill("status", "binary", "Binary");
  const pillEdit = addFacetPill("action", "edit", "Edit");
  const pillAdd = addFacetPill("action", "add", "Add");
  const pillDelete = addFacetPill("action", "delete", "Delete");

  const treeEl = reg(new FakeEl("div", { id: "px-tree", attrs: { role: "tree" } }));
  const treeEmpty = reg(new FakeEl("div", { id: "px-tree-empty", classes: ["tree-empty", "hidden"] }));
  const treeEmptyMsg = reg(new FakeEl("div", { id: "px-tree-empty-msg", classes: ["tree-empty-msg"] }));
  const treeEmptyActions = reg(new FakeEl("div", { id: "px-tree-empty-actions", classes: ["tree-empty-actions"] }));
  const resetFiltersBtn = reg(new FakeEl("button", { id: "px-reset-filters", classes: ["link-btn"], text: "Reset all filters" }));
  treeEmptyActions.appendChild(resetFiltersBtn);
  treeEmpty.appendChild(treeEmptyMsg);
  treeEmpty.appendChild(treeEmptyActions);

  const mkWs = (id, name, client) => {
    const ws = new FakeEl("div", { classes: ["tree-ws"], attrs: { "data-ws-id": id, "data-ws-name": name, "data-client": client, "data-role": "worker" } });
    const node = new FakeEl("div", { classes: ["tree-item", "ws-node"], attrs: { role: "treeitem", "aria-expanded": "true", tabindex: "-1" } });
    const grp = new FakeEl("div", { classes: ["tree-group", "ws-children"], attrs: { role: "group" } });
    ws.appendChild(node);
    ws.appendChild(grp);
    treeEl.appendChild(ws);
    return { ws, node, grp };
  };

  const mkCl = (wsObj, clNum, clKindVal, shelved, desc) => {
    const cl = new FakeEl("div", {
      classes: ["tree-cl"],
      attrs: {
        "data-cl": clNum,
        "data-cl-kind": clKindVal,
        "data-shelved": shelved ? "1" : "0",
        "data-default": clNum === "default" ? "1" : "0",
        "data-cl-search": `${clNum} ${desc} ${clKindVal}`.toLowerCase(),
      },
    });
    const node = new FakeEl("div", { classes: ["tree-item", "cl-node"], attrs: { role: "treeitem", "aria-expanded": "true", tabindex: "-1" } });
    const grp = new FakeEl("div", { classes: ["tree-group", "cl-files"], attrs: { role: "group" } });
    cl.appendChild(node);
    cl.appendChild(grp);
    wsObj.grp.appendChild(cl);
    return { cl, node, grp };
  };

  const mkFile = (clObj, attrs, selected = false) => {
    const row = new FakeEl("div", {
      classes: selected ? ["tree-item", "file-row", "selected"] : ["tree-item", "file-row"],
      attrs: { role: "treeitem", tabindex: selected ? "0" : "-1", "aria-selected": String(selected), ...attrs },
    });
    clObj.grp.appendChild(row);
    return row;
  };

  // Build 3 peer workspaces with 5 files total
  const ws1 = mkWs("ws-1", "peer-alpha", "dev_peer_1");
  const cl401 = mkCl(ws1, "401", "work", false, "Weapon recoil pass");
  const f1 = mkFile(cl401, {
    "data-diff-key": "k1",
    "data-ws-id": "ws-1", "data-ws-name": "peer-alpha", "data-client": "dev_peer_1",
    "data-cl": "401", "data-cl-kind": "work", "data-role": "worker",
    "data-action": "edit", "data-action-raw": "edit", "data-ext": "cpp",
    "data-overlap": "1", "data-locked": "0", "data-outdated": "0", "data-unresolved": "0", "data-shelved": "0", "data-binary": "0", "data-alert": "1",
    "data-depot": "//depot/Game/Source/Weapons/Weapon.cpp",
    "data-search": "peer-alpha dev_peer_1 401 weapon recoil pass //depot/game/source/weapons/weapon.cpp edit cpp",
  }, true);
  const f2 = mkFile(cl401, {
    "data-diff-key": "k2",
    "data-ws-id": "ws-1", "data-ws-name": "peer-alpha", "data-client": "dev_peer_1",
    "data-cl": "401", "data-cl-kind": "work", "data-role": "worker",
    "data-action": "add", "data-action-raw": "add", "data-ext": "uasset",
    "data-overlap": "0", "data-locked": "0", "data-outdated": "0", "data-unresolved": "0", "data-shelved": "0", "data-binary": "1", "data-alert": "0",
    "data-depot": "//depot/Game/Content/UI/Hud.uasset",
    "data-search": "peer-alpha dev_peer_1 401 weapon recoil pass //depot/game/content/ui/hud.uasset add uasset",
  });

  const ws2 = mkWs("ws-2", "peer-beta", "dev_peer_2");
  const cl402 = mkCl(ws2, "402", "work", false, "Weapon damage curve");
  const f3 = mkFile(cl402, {
    "data-diff-key": "k3",
    "data-ws-id": "ws-2", "data-ws-name": "peer-beta", "data-client": "dev_peer_2",
    "data-cl": "402", "data-cl-kind": "work", "data-role": "worker",
    "data-action": "edit", "data-action-raw": "edit", "data-ext": "cpp",
    "data-overlap": "1", "data-locked": "0", "data-outdated": "0", "data-unresolved": "0", "data-shelved": "0", "data-binary": "0", "data-alert": "1",
    "data-depot": "//depot/Game/Source/Weapons/Weapon.cpp",
    "data-search": "peer-beta dev_peer_2 402 weapon damage curve //depot/game/source/weapons/weapon.cpp edit cpp",
  });
  const f4 = mkFile(cl402, {
    "data-diff-key": "k4",
    "data-ws-id": "ws-2", "data-ws-name": "peer-beta", "data-client": "dev_peer_2",
    "data-cl": "402", "data-cl-kind": "work", "data-role": "worker",
    "data-action": "delete", "data-action-raw": "delete", "data-ext": "h",
    "data-overlap": "0", "data-locked": "0", "data-outdated": "1", "data-unresolved": "0", "data-shelved": "0", "data-binary": "0", "data-alert": "1",
    "data-depot": "//depot/Game/Source/Audio/Sound.h",
    "data-search": "peer-beta dev_peer_2 402 weapon damage curve //depot/game/source/audio/sound.h delete h",
  });

  const ws3 = mkWs("ws-3", "peer-gamma", "dev_peer_3");
  const cl403 = mkCl(ws3, "403", "review", true, "Inspect weapon recoil");
  const f5 = mkFile(cl403, {
    "data-diff-key": "k5",
    "data-ws-id": "ws-3", "data-ws-name": "peer-gamma", "data-client": "dev_peer_3",
    "data-cl": "403", "data-cl-kind": "review", "data-role": "worker",
    "data-action": "edit", "data-action-raw": "edit", "data-ext": "cpp",
    "data-overlap": "0", "data-locked": "0", "data-outdated": "0", "data-unresolved": "0", "data-shelved": "1", "data-binary": "0", "data-alert": "0",
    "data-depot": "//depot/Game/Source/Weapons/Weapon.cpp",
    "data-search": "peer-gamma dev_peer_3 403 inspect weapon recoil //depot/game/source/weapons/weapon.cpp edit cpp review",
  });

  // Guardrails overlap button
  const grPanel = reg(new FakeEl("div", { id: "px-panel-overlaps" }));
  const grBtn = new FakeEl("button", {
    classes: ["gr-item", "gr-clickable"],
    attrs: {
      "data-gr-depot": "//depot/Game/Source/Weapons/Weapon.cpp",
      "data-gr-primary": "dev_peer_1",
      "data-gr-conflict": "dev_peer_2",
    },
  });
  grPanel.appendChild(grBtn);

  // Diff viewer DOM
  const diffAct = reg(new FakeEl("span", { id: "px-diff-act" }));
  const diffPath = reg(new FakeEl("div", { id: "px-diff-path" }));
  const diffDir = reg(new FakeEl("span", { id: "px-diff-dir" }));
  const diffName = reg(new FakeEl("span", { id: "px-diff-name" }));
  const diffBadges = reg(new FakeEl("div", { id: "px-diff-badges" }));
  const diffRevs = reg(new FakeEl("span", { id: "px-diff-revs" }));
  const diffSubbar = reg(new FakeEl("span", { id: "px-diff-subbar" }));
  const diffStat = reg(new FakeEl("span", { id: "px-diff-stat" }));
  const diffBody = reg(new FakeEl("div", { id: "px-diff-body" }));
  const hunkPos = reg(new FakeEl("span", { id: "px-hunk-pos" }));

  bodyEl.appendChild(searchInput);
  bodyEl.appendChild(wsStrip);
  bodyEl.appendChild(filterToolbar);
  bodyEl.appendChild(activeChips);
  bodyEl.appendChild(treeEl);
  bodyEl.appendChild(treeEmpty);
  bodyEl.appendChild(grPanel);
  bodyEl.appendChild(diffBody);

  const diffsPayload = {
    k1: { key: "k1", workspace_id: "ws-1", workspace_name: "peer-alpha", p4client: "dev_peer_1", role: "worker", cl: "401", cl_description: "Weapon recoil pass", cl_kind: "work", depot_path: "//depot/Game/Source/Weapons/Weapon.cpp", rel_path: "Game/Source/Weapons/Weapon.cpp", action: "edit", file_type: "text", have_rev: 2, head_rev: 2, overlaps: ["dev_peer_2"], is_binary: false, added: 1, deleted: 0, lines: ["@@ -1,1 +1,2 @@ void UWeapon::Fire()", "+float Recoil = 1.5f;"] },
    k2: { key: "k2", workspace_id: "ws-1", workspace_name: "peer-alpha", p4client: "dev_peer_1", role: "worker", cl: "401", cl_description: "Weapon recoil pass", cl_kind: "work", depot_path: "//depot/Game/Content/UI/Hud.uasset", rel_path: "Game/Content/UI/Hud.uasset", action: "add", file_type: "binary+l", have_rev: 1, head_rev: 1, overlaps: [], is_binary: true, added: 0, deleted: 0, lines: [] },
    k3: { key: "k3", workspace_id: "ws-2", workspace_name: "peer-beta", p4client: "dev_peer_2", role: "worker", cl: "402", cl_description: "Weapon damage curve", cl_kind: "work", depot_path: "//depot/Game/Source/Weapons/Weapon.cpp", rel_path: "Game/Source/Weapons/Weapon.cpp", action: "edit", file_type: "text", have_rev: 2, head_rev: 2, overlaps: ["dev_peer_1"], is_binary: false, added: 1, deleted: 0, lines: ["@@ -1,1 +1,2 @@ void UWeapon::Damage()", "+float Damage = 25.f;"] },
    k4: { key: "k4", workspace_id: "ws-2", workspace_name: "peer-beta", p4client: "dev_peer_2", role: "worker", cl: "402", cl_description: "Weapon damage curve", cl_kind: "work", depot_path: "//depot/Game/Source/Audio/Sound.h", rel_path: "Game/Source/Audio/Sound.h", action: "delete", file_type: "text", have_rev: 1, head_rev: 3, overlaps: [], is_binary: false, added: 0, deleted: 1, lines: ["@@ -1,2 +1,1 @@", "-void PlayOld();"] },
    k5: { key: "k5", workspace_id: "ws-3", workspace_name: "peer-gamma", p4client: "dev_peer_3", role: "worker", cl: "403", cl_description: "Inspect weapon recoil", cl_kind: "review", depot_path: "//depot/Game/Source/Weapons/Weapon.cpp", rel_path: "Game/Source/Weapons/Weapon.cpp", action: "edit", file_type: "text", have_rev: 2, head_rev: 2, overlaps: [], is_binary: false, added: 1, deleted: 0, lines: ["@@ -1,1 +1,2 @@ void UWeapon::Review()", "+// review note"] },
  };
  const diffsData = reg(new FakeEl("script", { id: "px-diffs-data", text: JSON.stringify(diffsPayload) }));
  const metaData = reg(new FakeEl("script", { id: "px-meta-data", text: JSON.stringify({ initial_key: "k1", review_urls: {} }) }));
  bodyEl.appendChild(diffsData);
  bodyEl.appendChild(metaData);

  const locationObj = { pathname: "/workbench.html", search: "", hash: initialHash };
  const historyObj = {
    replaceState(_state, _title, url) {
      const idx = String(url).indexOf("#");
      locationObj.hash = idx >= 0 ? String(url).slice(idx) : "";
    },
  };

  const documentObj = {
    documentElement: rootEl,
    body: bodyEl,
    get activeElement() { return activeEl; },
    getElementById: (id) => byId.get(id) ?? null,
    querySelector: (sel) => rootEl.querySelector(sel),
    querySelectorAll: (sel) => rootEl.querySelectorAll(sel),
    contains: (node) => rootEl.contains(node),
    addEventListener(ev, fn) {
      if (!docListeners.has(ev)) docListeners.set(ev, []);
      docListeners.get(ev).push(fn);
    },
    createElement: (tag) => new FakeEl(tag),
    createTextNode: (txt) => new FakeTextNode(txt),
    createDocumentFragment: () => new FakeFragment(),
  };

  const windowObj = {
    location: locationObj,
    history: historyObj,
    localStorage: { getItem: () => null, setItem: () => {} },
    matchMedia: () => ({ matches: false }),
    addEventListener(ev, fn) {
      if (!winListeners.has(ev)) winListeners.set(ev, []);
      winListeners.get(ev).push(fn);
    },
    removeEventListener() {},
  };

  const sandbox = {
    document: documentObj,
    window: windowObj,
    localStorage: windowObj.localStorage,
    setTimeout,
    clearTimeout,
  };
  vm.runInNewContext(composed, sandbox, { filename: "workbench-bundle.js" });

  const fireDocKey = (key, target) => {
    const evt = {
      key,
      target: target ?? activeEl ?? bodyEl,
      defaultPrevented: false,
      preventDefault() { this.defaultPrevented = true; },
    };
    for (const fn of docListeners.get("keydown") ?? []) fn(evt);
    return evt;
  };

  const fireHashChange = (nextHash) => {
    locationObj.hash = nextHash;
    for (const fn of winListeners.get("hashchange") ?? []) fn({});
  };

  const visibleFileKeys = () =>
    [f1, f2, f3, f4, f5]
      .filter((r) => !r.classList.contains("hidden") && !r.closest(".tree-cl").classList.contains("hidden") && !r.closest(".tree-ws").classList.contains("hidden"))
      .map((r) => r.getAttribute("data-diff-key"));

  return {
    document: documentObj,
    window: windowObj,
    location: locationObj,
    getActiveElement: () => activeEl,
    searchInput, searchCount, searchClear, filterStatus, activeChips,
    wsStrip, wsPillAll, wsPill1, wsPill2, wsPill3,
    filterToolbar, pillReset, pillWork, pillReview, pillShelved, pillAlerts, pillOverlaps, pillOutdated, pillBinary, pillEdit, pillAdd, pillDelete,
    treeEl, treeEmpty, treeEmptyMsg, treeEmptyActions,
    ws1, ws2, ws3, cl401, cl402, cl403, f1, f2, f3, f4, f5,
    grBtn, diffAct, diffPath, diffDir, diffName, diffBadges, diffRevs, diffSubbar, diffStat, diffBody, hunkPos,
    fireDocKey, fireHashChange, visibleFileKeys,
  };
}

test("HTML workbench: composable multi-facet OR-within / AND-across filtering and live dynamic counts", () => {
  const h = createWorkbenchDomHarness();

  // Initial state: all 5 files visible
  assert.deepEqual(h.visibleFileKeys(), ["k1", "k2", "k3", "k4", "k5"]);
  assert.equal(h.pillWork.querySelector(".f-cnt").textContent, "4");
  assert.equal(h.pillReview.querySelector(".f-cnt").textContent, "1");
  assert.equal(h.pillOverlaps.querySelector(".f-cnt").textContent, "2");

  // Select 2 workspaces (OR within ws facet): ws-1 OR ws-2 -> 4 files visible, ws-3 hidden
  h.wsPill1.dispatch("click");
  h.wsPill2.dispatch("click");
  assert.deepEqual(h.visibleFileKeys(), ["k1", "k2", "k3", "k4"]);
  assert.equal(h.ws3.ws.classList.contains("hidden"), true);

  // Combine with status=overlaps (AND across facets): only k1 and k3 remain
  h.pillOverlaps.dispatch("click");
  assert.deepEqual(h.visibleFileKeys(), ["k1", "k3"]);

  // Dynamic cross-faceted counts update & 0-match pills get .is-zero
  assert.equal(h.pillWork.querySelector(".f-cnt").textContent, "2");
  assert.equal(h.pillReview.querySelector(".f-cnt").textContent, "0");
  assert.equal(h.pillReview.classList.contains("is-zero"), true);
  assert.equal(h.wsPill3.querySelector(".f-cnt").textContent, "0");
  assert.equal(h.wsPill3.classList.contains("is-zero"), true);

  // Reset all, then combine kind=review -> only k5 visible
  h.pillReset.dispatch("click");
  h.pillReview.dispatch("click");
  assert.deepEqual(h.visibleFileKeys(), ["k5"]);
});

test("HTML workbench: tokenized search query engine (multi-word AND, quoted phrase, -negation, qualifiers)", () => {
  const h = createWorkbenchDomHarness();

  // Multi-word AND
  h.searchInput.value = "weapon edit";
  h.searchInput.dispatch("input");
  assert.deepEqual(h.visibleFileKeys(), ["k1", "k3", "k5"]);

  // Quoted phrase
  h.searchInput.value = '"weapon recoil"';
  h.searchInput.dispatch("input");
  assert.deepEqual(h.visibleFileKeys(), ["k1", "k2", "k5"]);

  // -negation (-ext:uasset)
  h.searchInput.value = "-ext:uasset";
  h.searchInput.dispatch("input");
  assert.deepEqual(h.visibleFileKeys(), ["k1", "k3", "k4", "k5"]);

  // Qualifiers: ws:, cl:, kind:, action:, is:, ext:
  h.searchInput.value = "ws:peer-gamma";
  h.searchInput.dispatch("input");
  assert.deepEqual(h.visibleFileKeys(), ["k5"]);

  h.searchInput.value = "cl:402 action:delete";
  h.searchInput.dispatch("input");
  assert.deepEqual(h.visibleFileKeys(), ["k4"]);

  h.searchInput.value = "kind:review ext:cpp";
  h.searchInput.dispatch("input");
  assert.deepEqual(h.visibleFileKeys(), ["k5"]);

  h.searchInput.value = "is:overlap ws:peer-alpha";
  h.searchInput.dispatch("input");
  assert.deepEqual(h.visibleFileKeys(), ["k1"]);
});

test("HTML workbench: active filter chips and guided zero-result recovery", () => {
  const h = createWorkbenchDomHarness();

  // Combine ws-1 + kind=review + query "nope" -> 0 matches
  h.wsPill1.dispatch("click");
  h.pillReview.dispatch("click");
  h.searchInput.value = "nope";
  h.searchInput.dispatch("input");

  assert.deepEqual(h.visibleFileKeys(), []);
  assert.equal(h.activeChips.classList.contains("hidden"), false);
  const chips = h.activeChips.querySelectorAll(".active-chip");
  assert.equal(chips.length, 3);
  assert.ok(chips[0].textContent.includes("peer-alpha"));
  assert.ok(chips[1].textContent.includes("Review"));
  assert.ok(chips[2].textContent.includes('"nope"'));

  // Zero-result recovery card explains active constraints with one-click removal buttons
  assert.equal(h.treeEmpty.classList.contains("hidden"), false);
  assert.equal(h.treeEmptyMsg.textContent, 'No files match: peer-alpha + Review + query "nope"');
  const recoveryBtns = h.treeEmptyActions.querySelectorAll(".link-btn");
  assert.equal(recoveryBtns.length, 4);
  assert.equal(recoveryBtns[0].textContent, 'Remove "peer-alpha"');
  assert.equal(recoveryBtns[1].textContent, 'Remove "Review"');
  assert.equal(recoveryBtns[2].textContent, "Clear search");
  assert.equal(recoveryBtns[3].textContent, "Reset all filters");

  // Click chip for "nope" -> still 0 matches (peer-alpha + Review)
  chips[2].dispatch("click");
  assert.equal(h.searchInput.value, "");
  assert.equal(h.treeEmpty.classList.contains("hidden"), false);

  // Click one-click recovery button Remove "Review" -> recovers k1, k2 and hides empty state
  const removeReviewBtn = h.treeEmptyActions.querySelectorAll(".link-btn").find((b) => b.textContent === 'Remove "Review"');
  assert.ok(removeReviewBtn);
  removeReviewBtn.dispatch("click");
  assert.equal(h.treeEmpty.classList.contains("hidden"), true);
  assert.deepEqual(h.visibleFileKeys(), ["k1", "k2"]);
});

test("HTML workbench: interactive Guardrails overlap jump and a/A alert navigation", () => {
  const h = createWorkbenchDomHarness();

  // Apply blocking filter (kind=review) and collapse ws-1 & cl-401
  h.pillReview.dispatch("click");
  h.ws1.node.setAttribute("aria-expanded", "false");
  h.ws1.grp.classList.add("collapsed");
  h.cl401.node.setAttribute("aria-expanded", "false");
  h.cl401.grp.classList.add("collapsed");
  assert.deepEqual(h.visibleFileKeys(), ["k5"]);

  // Click Guardrails overlap button -> clears blocking filter, expands ancestors, selects k1, renders diff
  h.grBtn.dispatch("click");
  assert.equal(h.ws1.node.getAttribute("aria-expanded"), "true");
  assert.equal(h.cl401.node.getAttribute("aria-expanded"), "true");
  assert.equal(h.f1.classList.contains("selected"), true);
  assert.equal(h.diffName.textContent, "Weapon.cpp");
  assert.ok(h.diffBody.textContent.includes("Recoil = 1.5f"));

  // Press `a` / `A` to step forward/backward through visible alert files (k1 -> k3 -> k4 -> k1)
  h.fireDocKey("a", h.f1);
  assert.equal(h.f3.classList.contains("selected"), true);
  assert.ok(h.diffBody.textContent.includes("Damage = 25.f"));

  h.fireDocKey("a", h.f3);
  assert.equal(h.f4.classList.contains("selected"), true);
  assert.equal(h.diffName.textContent, "Sound.h");

  h.fireDocKey("A", h.f4);
  assert.equal(h.f3.classList.contains("selected"), true);
});

test("HTML workbench: URL hash state persistence and hashchange restore", () => {
  const h = createWorkbenchDomHarness();

  // Updating filters + search + file syncs location.hash
  h.wsPill1.dispatch("click");
  h.pillOverlaps.dispatch("click");
  h.searchInput.value = "weapon";
  h.searchInput.dispatch("input");
  assert.equal(h.location.hash, "#ws=ws-1&status=overlaps&q=weapon&file=k1");

  // Booting a fresh workbench from a pre-populated location.hash restores filter + diff
  const h2 = createWorkbenchDomHarness({ initialHash: "#kind=review&file=k5" });
  assert.deepEqual(h2.visibleFileKeys(), ["k5"]);
  assert.equal(h2.f5.classList.contains("selected"), true);
  assert.ok(h2.diffBody.textContent.includes("review note"));

  // Firing hashchange updates filters and selected diff
  h2.fireHashChange("#status=outdated&file=k4");
  assert.deepEqual(h2.visibleFileKeys(), ["k4"]);
  assert.equal(h2.f4.classList.contains("selected"), true);
  assert.equal(h2.diffName.textContent, "Sound.h");

  // Bogus hash facet values are ignored cleanly without phantom chips or 0-match lockouts
  h2.fireHashChange("#status=bogus&kind=nope&action=invalid");
  assert.deepEqual(h2.visibleFileKeys(), ["k1", "k2", "k3", "k4", "k5"]);
  assert.equal(h2.activeChips.classList.contains("hidden"), true);

  // Navigating back to empty hash "" resets active filters and search query
  h2.fireHashChange("#status=outdated&q=sound");
  assert.deepEqual(h2.visibleFileKeys(), ["k4"]);
  h2.fireHashChange("");
  assert.deepEqual(h2.visibleFileKeys(), ["k1", "k2", "k3", "k4", "k5"]);
  assert.equal(h2.searchInput.value, "");
});

test("HTML workbench: uppercase wsId matching, quoted literal tokens, and empty shelved CL qualifiers", () => {
  const h = createWorkbenchDomHarness();
  // Mutate ws1 + its pill and rows to uppercase workspace ID ("WS-Alpha")
  h.ws1.ws.setAttribute("data-ws-id", "WS-Alpha");
  h.wsPill1.setAttribute("data-value", "WS-Alpha");
  h.f1.setAttribute("data-ws-id", "WS-Alpha");
  h.f2.setAttribute("data-ws-id", "WS-Alpha");

  // Add an empty shelved CL (cl-420) under ws1
  const ElCtor = h.ws1.ws.constructor;
  const emptyCl = new ElCtor("div", {
    classes: ["tree-cl"],
    attrs: {
      "data-cl": "420",
      "data-cl-kind": "work",
      "data-shelved": "1",
      "data-default": "0",
      "data-cl-search": "cl 420 shelved wip peer-alpha dev_peer_1",
    },
  });
  const emptyClNode = new ElCtor("div", { classes: ["tree-item", "cl-node"], attrs: { role: "treeitem", "aria-expanded": "true" } });
  const emptyClGrp = new ElCtor("div", { classes: ["tree-group", "cl-files"] });
  emptyCl.appendChild(emptyClNode);
  emptyCl.appendChild(emptyClGrp);
  h.ws1.grp.appendChild(emptyCl);

  // Selecting uppercase workspace pill shows WS-Alpha files (not hidden by case mismatch)
  h.wsPill1.dispatch("click");
  assert.deepEqual(h.visibleFileKeys(), ["k1", "k2"]);
  assert.equal(h.ws1.ws.classList.contains("hidden"), false);
  h.wsPill1.dispatch("click"); // toggle off

  // Quoted literal "ws:foo" is treated as literal text (matches nothing), not as ws: qualifier
  h.searchInput.value = '"ws:peer-alpha"';
  h.searchInput.dispatch("input");
  assert.deepEqual(h.visibleFileKeys(), []);

  // Structured CL-level qualifiers match empty shelved CL 420, while file-only qualifiers hide it
  h.searchInput.value = "cl:420 kind:shelved";
  h.searchInput.dispatch("input");
  assert.equal(emptyCl.classList.contains("hidden"), false);

  h.searchInput.value = "cl:420 ext:cpp";
  h.searchInput.dispatch("input");
  assert.equal(emptyCl.classList.contains("hidden"), true);
});

test("HTML workbench: WAI-ARIA toolbar roving tabindex and polite live status without stealing search focus", () => {
  const h = createWorkbenchDomHarness();

  // Roving tabindex inside #px-filter-toolbar via ArrowRight / ArrowLeft / End / Home
  h.pillReset.focus();
  assert.equal(h.pillReset.getAttribute("tabindex"), "0");
  h.pillReset.dispatch("keydown", { key: "ArrowRight" });
  assert.equal(h.getActiveElement(), h.pillWork);
  assert.equal(h.pillWork.getAttribute("tabindex"), "0");
  assert.equal(h.pillReset.getAttribute("tabindex"), "-1");

  h.pillWork.dispatch("keydown", { key: "End" });
  assert.equal(h.getActiveElement(), h.pillDelete);
  assert.equal(h.pillDelete.getAttribute("tabindex"), "0");

  h.pillDelete.dispatch("keydown", { key: "ArrowLeft" });
  assert.equal(h.getActiveElement(), h.pillAdd);
  assert.equal(h.pillAdd.getAttribute("tabindex"), "0");

  h.pillAdd.dispatch("keydown", { key: "Home" });
  assert.equal(h.getActiveElement(), h.pillReset);
  assert.equal(h.pillReset.getAttribute("tabindex"), "0");

  // Typing in search must NOT steal focus and must update polite live status cleanly
  h.searchInput.focus();
  h.searchInput.value = "sound";
  h.searchInput.dispatch("input");
  assert.equal(h.getActiveElement(), h.searchInput);
  assert.equal(h.filterStatus.textContent, "Showing 1 of 5 files across 1 workspace");

  h.searchInput.value = "does-not-exist";
  h.searchInput.dispatch("input");
  assert.equal(h.getActiveElement(), h.searchInput);
  assert.equal(h.filterStatus.textContent, "No files match the active filters");
});

/* -------------------------------------------------------------------------- */
/* 10. GPUI panel.js Unit & Behavior Tests (clKind, Facets, Overlaps, Keys)   */
/* -------------------------------------------------------------------------- */

const FAKE_THEME = {
  background: "#1e1e1e",
  raised: "#252526",
  border: "#3c3c3c",
  hover: "#2a2d2e",
  selected: "#094771",
  foreground: "#d4d4d4",
  muted: "#9d9d9d",
  dim: "#6e6e6e",
  ansi1: "#f48771",
  ansi2: "#89d185",
  ansi3: "#cca700",
  ansi4: "#3794ff",
  ansi5: "#b180d7",
  ansi6: "#75beff",
};

function createFakeGpui() {
  const makeNode = (tag, meta = {}) => {
    const node = {
      _tag: tag,
      _id: null,
      _h: null,
      _children: [],
      _onClick: null,
      _onItemClick: null,
      _tooltip: null,
      _roundedFull: false,
      ...meta,
    };
    const proxy = new Proxy(node, {
      get(target, prop) {
        if (typeof prop === "string" && prop.startsWith("_")) return target[prop];
        if (prop === "id") return (v) => { target._id = v; return proxy; };
        if (prop === "h") return (v) => { target._h = v; return proxy; };
        if (prop === "child") return (c) => { if (c !== undefined && c !== null) target._children.push(c); return proxy; };
        if (prop === "children") return (arr) => { if (Array.isArray(arr)) target._children.push(...arr); return proxy; };
        if (prop === "when") return (cond, fn) => { if (cond && typeof fn === "function") fn(proxy); return proxy; };
        if (prop === "on_click") return (fn) => { target._onClick = fn; return proxy; };
        if (prop === "on_item_click") return (fn) => { target._onItemClick = fn; return proxy; };
        if (prop === "tooltip") return (tip) => { target._tooltip = tip; return proxy; };
        if (prop === "rounded_full") return () => { target._roundedFull = true; return proxy; };
        if (prop === "hover") return () => proxy;
        return () => proxy;
      },
    });
    return proxy;
  };
  return {
    div: () => makeNode("div"),
    v_flex: () => makeNode("v_flex"),
    h_flex: () => makeNode("h_flex"),
    svg: (src) => makeNode("svg", { _src: src }),
    Scrollbar: { vertical: (id) => makeNode("scrollbar", { _id: id }) },
    v_virtual_list: (id, count, sizes, keyFn, renderRange) =>
      makeNode("v_virtual_list", { _id: id, _count: count, _sizes: sizes, _keyFn: keyFn, _renderRange: renderRange }),
  };
}

function findNodeById(node, id) {
  if (!node || typeof node !== "object") return null;
  if (node._id === id) return node;
  for (const child of node._children ?? []) {
    const hit = findNodeById(child, id);
    if (hit) return hit;
  }
  return null;
}

function findAllNodes(node, pred, out = []) {
  if (!node || typeof node !== "object") return out;
  if (pred(node)) out.push(node);
  for (const child of node._children ?? []) {
    findAllNodes(child, pred, out);
  }
  return out;
}

function collectNodeText(node, out = []) {
  if (node === null || node === undefined) return out;
  if (typeof node === "string" || typeof node === "number") {
    out.push(String(node));
    return out;
  }
  if (typeof node === "object" && Array.isArray(node._children)) {
    for (const child of node._children) collectNodeText(child, out);
  }
  return out;
}

function collectNodeSvgs(node, out = []) {
  if (!node || typeof node !== "object") return out;
  if (node._tag === "svg" && typeof node._src === "string") {
    out.push(node._src);
  }
  if (Array.isArray(node._children)) {
    for (const child of node._children) collectNodeSvgs(child, out);
  }
  return out;
}

function loadPxModule(herdrEnv = {}) {
  const src = fs.readFileSync(path.join(MOD_DIR, "px.js"), "utf8");
  const stripped = src
    .replace(/^import\s+[\s\S]*?from\s+["'][^"']+["'];\s*$/gm, "")
    .replace(/^export\s*\{[\s\S]*?\};\s*$/gm, "")
    .replace(/^export\s+(?:async\s+)?function\s+/gm, (m) => m.replace(/^export\s+/, ""))
    .replace(/^export\s+const\s+/gm, "const ");

  const gpui = createFakeGpui();
  const mockEnv = {
    div: gpui.div,
    h_flex: gpui.h_flex,
    exec: herdrEnv.exec ?? (async () => ({ code: 0, stdout: "{}", stderr: "" })),
    spaces: herdrEnv.spaces ?? (() => []),
    panes: herdrEnv.panes ?? (() => []),
    focused: herdrEnv.focused ?? (() => null),
    buildUnifiedRows,
    buildSplitRows,
    diffWidth,
    splitDiffWidth,
    palette,
    statRatio,
    console,
  };

  const wrapped = `${stripped}\n;({ MOD, SELECTION, DIFF_CACHE, icon, isBinary, explain, hostKey, pathUnder, spaceCwds, activeTarget, makeDiffCacheKey, linesEqual, fetchTree, fetchFileDiff, fetchRecent, sendCheckpoint, launchReview, diffRow, splitDiffRow, diffStatBar, statChips, actionBadge, buildUnifiedRows, buildSplitRows, diffWidth, splitDiffWidth, palette });`;
  return vm.runInNewContext(wrapped, mockEnv, { filename: "px.js" });
}

function loadPanelModule(opts = {}) {
  const src = fs.readFileSync(path.join(MOD_DIR, "panel.js"), "utf8");
  const stripped = src
    .replace(/^import\s+[\s\S]*?from\s+["'][^"']+["'];\s*$/gm, "")
    .replace(/^export\s+function\s+/gm, "function ")
    .replace(/^export\s+class\s+/gm, "class ");

  const sharedState = opts.sharedState ?? new Map();
  const sharedWrites = [];
  const storage = opts.storage ?? new Map();
  const diffLoads = [];
  const treeFetches = [];
  const recentFetches = [];
  const checkpoints = [];
  const overlays = [];
  let closeOverlayCount = 0;
  let currentProps = opts.props ?? {};
  let spaceList = opts.spaces ?? [{ id: "sp-1", active: true, folder: "/tmp/p1", tabs: [{ id: "t-1", active: true }] }];
  let paneList = opts.panes ?? [];
  let focusedState = opts.focused ?? null;
  let terminalList = opts.terminals ?? [];
  let layoutState = opts.layout ?? { id: "perforce-sidecar", type: "block", content: { mod: "perforce-sidecar" } };
  let windowState = opts.window ?? { active: true };

  const gpui = createFakeGpui();
  const pxReal = loadPxModule({
    spaces: () => spaceList,
    panes: () => paneList,
    focused: () => focusedState,
  });

  const mockEnv = {
    ...gpui,
    VirtualListScrollHandle: {
      new: () => ({ scrolledTo: [], scroll_to_item(idx, align) { this.scrolledTo.push({ idx, align }); } }),
    },
    spaces: () => spaceList,
    panes: () => paneList,
    focused: () => focusedState,
    terminals: () => terminalList,
    layout: () => layoutState,
    window: () => windowState,
    theme: () => opts.theme ?? FAKE_THEME,
    settings: () => opts.settings ?? { dark: true },
    run: () => {},
    shared: (k) => sharedState.get(k),
    setShared: (k, v) => {
      sharedWrites.push({ key: k, value: v });
      sharedState.set(k, v);
    },
    openOverlay: (cfg) => { overlays.push(cfg); },
    closeOverlay: () => { closeOverlayCount++; },
    props: () => currentProps,
    nextCommand: () => new Promise(() => {}),
    Recent: "Recent" in opts ? opts.Recent : Recent,
    PX: {
      ...pxReal,
      fetchTree: async (target, cached, workspace) => {
        treeFetches.push({ target: target ? { ...target } : target, cached, workspace });
        if (opts.fetchTree) return opts.fetchTree(target, cached, workspace);
        return { workspaces: [], active_overlaps: [], pending_approvals: [] };
      },
      fetchFileDiff: async (target, wsId, depot, limit, shelved, basis) => {
        diffLoads.push({
          target: target ? { ...target } : target,
          wsId,
          depot,
          limit,
          shelved,
          basis: basis ? { ...basis } : basis,
        });
        if (opts.fetchFileDiff) return opts.fetchFileDiff(target, wsId, depot, limit, shelved, basis);
        return { lines: ["@@ -1,1 +1,2 @@", "+ok"], added: 1, deleted: 0, is_binary: false };
      },
      fetchRecent: async (target, recentOpts) => {
        recentFetches.push({
          target: target ? { ...target } : target,
          opts: recentOpts ? { ...recentOpts } : recentOpts,
        });
        if (opts.fetchRecent) return opts.fetchRecent(target, recentOpts);
        return { files: [], available_turns: [], turn: null };
      },
      sendCheckpoint: async (target, cpOpts) => {
        checkpoints.push({
          target: target ? { ...target } : target,
          opts: cpOpts ? { ...cpOpts } : cpOpts,
        });
        if (opts.sendCheckpoint) return opts.sendCheckpoint(target, cpOpts);
        return { ok: true };
      },
    },
    localStorage: {
      getItem: (k) => (storage.has(k) ? storage.get(k) : null),
      setItem: (k, v) => storage.set(k, String(v)),
    },
    console,
  };

  const wrapped = `${stripped}\n;({ clKind, copyMenu, Panel });`;
  const exports = vm.runInNewContext(wrapped, mockEnv, { filename: "panel.js" });
  return {
    ...exports,
    sharedState,
    sharedWrites,
    storage,
    diffLoads,
    treeFetches,
    recentFetches,
    checkpoints,
    overlays,
    get closeOverlays() { return closeOverlayCount; },
    setProps: (next) => { currentProps = next; },
    setSpaces: (next) => { spaceList = next; },
    setPanes: (next) => { paneList = next; },
    setFocused: (next) => { focusedState = next; },
    setTerminals: (next) => { terminalList = next; },
    setLayout: (next) => { layoutState = next; },
    setWindow: (next) => { windowState = next; },
  };
}

function loadDiffModule(opts = {}) {
  const src = fs.readFileSync(path.join(MOD_DIR, "diff.js"), "utf8");
  const stripped = src
    .replace(/^import\s+[\s\S]*?from\s+["'][^"']+["'];\s*$/gm, "")
    .replace(/^export\s+class\s+/gm, "class ");

  const sharedState = opts.sharedState ?? new Map();
  const sharedWrites = [];
  const storage = opts.storage ?? new Map();
  const diffLoads = [];
  const overlays = [];
  let spaceList = opts.spaces ?? [{ id: "sp-1", active: true, tabs: [{ id: "t-1", active: true }] }];
  let paneProps = opts.props ?? { view: "diff", space: "sp-1" };

  const gpui = createFakeGpui();
  const pxReal = loadPxModule({ spaces: () => spaceList });

  const mockEnv = {
    ...gpui,
    VirtualListScrollHandle: {
      new: () => ({ scrolledTo: [], scroll_to_item(idx, align) { this.scrolledTo.push({ idx, align }); } }),
    },
    spaces: () => spaceList,
    panes: () => opts.panes ?? [],
    theme: () => opts.theme ?? FAKE_THEME,
    settings: () => opts.settings ?? { dark: true },
    window: () => opts.window ?? { active: true },
    shared: (k) => sharedState.get(k),
    setShared: (k, v) => {
      sharedWrites.push({ key: k, value: v });
      sharedState.set(k, v);
    },
    openOverlay: "openOverlay" in opts ? opts.openOverlay : ((cfg) => { overlays.push(cfg); }),
    props: () => paneProps,
    Recent: "Recent" in opts ? opts.Recent : Recent,
    PX: {
      ...pxReal,
      fetchFileDiff: async (target, wsId, depot, limit, shelved, basis) => {
        diffLoads.push({
          target: target ? { ...target } : target,
          wsId,
          depot,
          limit,
          shelved,
          basis: basis ? { ...basis } : basis,
        });
        if (opts.fetchFileDiff) return opts.fetchFileDiff(target, wsId, depot, limit, shelved, basis);
        return { lines: ["@@ -1,1 +1,2 @@", "+ok"], added: 1, deleted: 0, is_binary: false };
      },
    },
    localStorage: {
      getItem: (k) => (storage.has(k) ? storage.get(k) : null),
      setItem: (k, v) => storage.set(k, String(v)),
    },
    console,
  };

  const wrapped = `${stripped}\n;({ DiffPane, selKey });`;
  const exports = vm.runInNewContext(wrapped, mockEnv, { filename: "diff.js" });
  return {
    ...exports,
    sharedState,
    sharedWrites,
    storage,
    diffLoads,
    overlays,
    setSpaces: (next) => { spaceList = next; },
    setProps: (next) => { paneProps = next; },
  };
}

test("GPUI panel.js: clKind(ws, cl) priority (explicit kind, task_key, description conventions, workspace role)", () => {
  const { clKind } = loadPanelModule();

  // Explicit cl.kind wins over description and workspace role
  assert.equal(clKind({ role: "reviewer" }, { kind: "work", description: "#review", task_key: "review-1" }), "work");
  assert.equal(clKind({ role: "worker" }, { kind: "review", description: "normal task", task_key: "feat-1" }), "review");

  // task_key convention
  assert.equal(clKind({ role: "worker" }, { kind: "", task_key: "review-dash", description: "check" }), "review");
  assert.equal(clKind({ role: "worker" }, { kind: "", task_key: "qa-review-pass", description: "check" }), "review");

  // description conventions: #review, [review], review:, review handoff, unshelved from
  assert.equal(clKind({ role: "worker" }, { kind: "", description: "Inspect recoil #review" }), "review");
  assert.equal(clKind({ role: "worker" }, { kind: "", description: "[Review] Weapon balance" }), "review");
  assert.equal(clKind({ role: "worker" }, { kind: "", description: "review: check shader" }), "review");
  assert.equal(clKind({ role: "worker" }, { kind: "", description: "Review handoff from peer-1" }), "review");
  assert.equal(clKind({ role: "worker" }, { kind: "", description: "Unshelved from CL 401" }), "review");

  // Workspace role fallback
  assert.equal(clKind({ role: "reviewer" }, { kind: "", description: "General check" }), "review");
  assert.equal(clKind({ role: "worker" }, { kind: "", description: "General work" }), "work");
});

test("GPUI panel.js: composable ws/kind/status filters, cross-faceted counts, alertClick, a/A, f, and two-stage Esc", () => {
  const { Panel, diffLoads } = loadPanelModule();
  const panel = new Panel();
  const cx = {
    focus_handle: () => ({ focus() {} }),
    timer: { every() {} },
    spawn(fn) { fn(cx); },
    notify() { cx.notifies++; },
    stop_propagation() { cx.stopped++; },
    notifies: 0,
    stopped: 0,
  };
  panel.init(cx);
  panel.space = "sp-1";
  panel.target = { cwd: "/tmp/p1", on: null };
  panel.loaded = true;
  panel.tree = {
    workspaces: [
      {
        workspace_id: "ws-1", name: "peer-alpha", p4client: "dev_peer_1", role: "worker", opened_total: 2,
        changelists: [{
          change: "401", kind: "work", description: "Weapon recoil", shelved: false,
          files: [
            { depot_path: "//depot/Game/Source/Weapons/Weapon.cpp", rel_path: "Game/Source/Weapons/Weapon.cpp", action: "edit", overlaps: ["dev_peer_2"] },
            { depot_path: "//depot/Game/Content/UI/Hud.uasset", rel_path: "Game/Content/UI/Hud.uasset", action: "add", overlaps: [] },
          ],
        }],
      },
      {
        workspace_id: "ws-2", name: "peer-beta", p4client: "dev_peer_2", role: "worker", opened_total: 2,
        changelists: [{
          change: "402", kind: "work", description: "Weapon spread", shelved: false,
          files: [
            { depot_path: "//depot/Game/Source/Weapons/Weapon.cpp", rel_path: "Game/Source/Weapons/Weapon.cpp", action: "edit", overlaps: ["dev_peer_1"] },
            { depot_path: "//depot/Game/Source/Audio/Sound.h", rel_path: "Game/Source/Audio/Sound.h", action: "edit", have_rev: 1, head_rev: 3, overlaps: [] },
          ],
        }],
      },
      {
        workspace_id: "ws-3", name: "peer-gamma", p4client: "dev_peer_3", role: "worker", opened_total: 1,
        changelists: [{
          change: "403", kind: "review", description: "Inspect weapon", shelved: true,
          files: [
            { depot_path: "//depot/Game/Source/Weapons/Weapon.cpp", rel_path: "Game/Source/Weapons/Weapon.cpp", action: "edit", overlaps: [] },
          ],
        }],
      },
    ],
    active_overlaps: [
      { depot_path: "//depot/Game/Source/Weapons/Weapon.cpp", primary_client: "dev_peer_1", conflicting_client: "dev_peer_2" },
    ],
    pending_approvals: [],
  };
  panel.rebuild();

  // Composable wsFilter (OR) + statusFilter (AND) + cross-faceted counts
  panel.toggleWsFilter("ws-1", cx);
  panel.toggleWsFilter("ws-2", cx);
  panel.toggleStatusFilter("overlaps", cx);
  const visibleFks = Array.from(panel.rows.filter((r) => r.kind === "file").map((r) => r.fk));
  assert.deepEqual(visibleFks, [
    "ws-1\0//depot/Game/Source/Weapons/Weapon.cpp",
    "ws-2\0//depot/Game/Source/Weapons/Weapon.cpp",
  ]);
  // Cross-faceted counts: ws-3 has 0 overlap files, kind.work has 2, kind.review has 0, status.outdated has 1
  assert.equal(panel.filterCounts.ws.get("ws-1").matched, 1);
  assert.equal(panel.filterCounts.ws.get("ws-2").matched, 1);
  assert.equal(panel.filterCounts.ws.get("ws-3").matched, 0);
  assert.equal(panel.filterCounts.kind.work, 2);
  assert.equal(panel.filterCounts.kind.review, 0);
  assert.equal(panel.filterCounts.status.outdated, 1);

  // alertClick("ov:0") clears blocking filter (kind=review), expands collapsed ws/cl, selects conflicting file
  panel.clearFilters(cx);
  panel.toggleKindFilter("review", cx);
  panel.collapsed[panel.wsFoldKey("ws-1")] = true;
  panel.collapsed[panel.clFoldKey("ws-1", "401")] = true;
  panel.rebuild();
  panel.alertClick("ov:0", cx);
  assert.equal(panel.kindFilter.size, 0);
  assert.equal(panel.isWsCollapsed("ws-1"), false);
  assert.equal(panel.selKey, "ws-1\0//depot/Game/Source/Weapons/Weapon.cpp");
  assert.ok(diffLoads.some((d) => d.wsId === "ws-1" && d.depot === "//depot/Game/Source/Weapons/Weapon.cpp"));

  // `a` / `A` alert stepping through alert files (ws-1 Weapon.cpp -> ws-2 Weapon.cpp -> ws-2 Sound.h -> back)
  panel.key({ key: "a" }, cx);
  assert.equal(panel.selKey, "ws-2\0//depot/Game/Source/Weapons/Weapon.cpp");
  panel.key({ key: "a" }, cx);
  assert.equal(panel.selKey, "ws-2\0//depot/Game/Source/Audio/Sound.h");
  panel.key({ key: "A" }, cx);
  assert.equal(panel.selKey, "ws-2\0//depot/Game/Source/Weapons/Weapon.cpp");

  // `f` preset cycling: all -> alerts -> overlaps -> work -> review -> shelved -> all
  const visitedPresets = [];
  for (let i = 0; i < 6; i++) {
    panel.key({ key: "f" }, cx);
    visitedPresets.push(panel.currentPreset());
  }
  assert.deepEqual(visitedPresets, ["alerts", "overlaps", "work", "review", "shelved", "all"]);

  // `Esc` two-stage close/clear: 1st Esc closes diff (preserves active filter), 2nd Esc clears filters
  panel.toggleStatusFilter("alerts", cx);
  panel.select(panel.fileBy.get("ws-1\0//depot/Game/Source/Weapons/Weapon.cpp"));
  assert.ok(panel.selKey);
  assert.equal(panel.hasActiveFilters(), true);

  panel.key({ key: "escape" }, cx);
  assert.equal(panel.selKey, null, "1st Esc must close selected diff");
  assert.equal(panel.hasActiveFilters(), true, "1st Esc must keep active filters intact");

  panel.key({ key: "escape" }, cx);
  assert.equal(panel.hasActiveFilters(), false, "2nd Esc must clear active filters");

  // Binary + Action facets, cross-collapsed jumpAlert, and workspace/CL alert symmetry
  panel.tree.workspaces[0].changelists[0].files[1].file_type = "binary+l";
  panel.rebuild();
  panel.toggleActionFilter("add", cx);
  panel.toggleStatusFilter("binary", cx);
  assert.deepEqual(
    Array.from(panel.rows.filter((r) => r.kind === "file").map((r) => r.fk)),
    ["ws-1\0//depot/Game/Content/UI/Hud.uasset"]
  );
  // Workspace row alert count matches filtered CL alert count under active filters
  const ws1Row = panel.rows.find((r) => r.kind === "ws" && r.ws.workspace_id === "ws-1");
  const cl401Row = panel.rows.find((r) => r.kind === "cl" && r.cl.change === "401");
  assert.equal(ws1Row.ovCount, cl401Row.overlapCount);

  // Cross-collapsed-workspace jumpAlert expands collapsed ws-2 to reach Sound.h
  panel.clearFilters(cx);
  panel.collapsed[panel.wsFoldKey("ws-2")] = true;
  panel.rebuild();
  panel.select(panel.fileBy.get("ws-1\0//depot/Game/Source/Weapons/Weapon.cpp"));
  panel.key({ key: "a" }, cx);
  assert.equal(panel.isWsCollapsed("ws-2"), false, "jumpAlert must expand collapsed workspace with alert");
  assert.equal(panel.selKey, "ws-2\0//depot/Game/Source/Weapons/Weapon.cpp");
});

/* -------------------------------------------------------------------------- */
/* 11. Host-Scoped Stability Across Herdr Space Switches (px, panel, diff)    */
/* -------------------------------------------------------------------------- */

test("GPUI px.js: hostKey, pathUnder (POSIX/Windows), spaceCwds, and same-host activeTarget fallback", () => {
  const spaceA = { id: "sp-a", active: true, folder: "/work/ws-a", tabs: [{ id: "ta", active: true }] };
  const spaceEmpty = { id: "sp-empty", active: false, folder: null, tabs: [{ id: "te", active: true }] };
  const spaceRemote = { id: "sp-vps", active: false, machine: "vps", folder: "/srv/ws-vps", tabs: [{ id: "tv", active: true }] };
  const px = loadPxModule({
    spaces: () => [spaceA, spaceEmpty, spaceRemote],
    panes: () => [{ tab: "ta", cwd: "/work/ws-a/Source" }],
    focused: () => ({ space: "sp-a", pane: "p1", cwd: "/work/ws-a/Source/Weapons" }),
  });

  assert.equal(px.hostKey(null), "");
  assert.equal(px.hostKey(undefined), "");
  assert.equal(px.hostKey("vps"), "vps");

  // POSIX & Windows containment
  assert.equal(px.pathUnder("/work/ws-a/Source", "/work/ws-a"), true);
  assert.equal(px.pathUnder("/work/ws-a", "/work/ws-a/"), true);
  assert.equal(px.pathUnder("/work/ws-ab", "/work/ws-a"), false);
  assert.equal(px.pathUnder("C:/Work/WS-A/Source", "c:\\work\\ws-a\\"), true);
  assert.equal(px.pathUnder("C:\\Work\\WS-AB", "C:\\Work\\WS-A"), false);

  // spaceCwds returns only paths belonging to that space
  assert.deepEqual(Array.from(px.spaceCwds(spaceA)), [
    "/work/ws-a/Source/Weapons",
    "/work/ws-a/Source",
    "/work/ws-a",
  ]);
  assert.deepEqual(Array.from(px.spaceCwds(spaceEmpty)), []);

  // Empty local space reuses same-host fallback cwd (or another local space's cwd), never a remote space
  assert.deepEqual({ ...px.activeTarget(spaceEmpty, { cwd: "/work/prev", on: null }) }, { cwd: "/work/prev", on: null });
  assert.deepEqual({ ...px.activeTarget(spaceEmpty, { cwd: "/srv/other", on: "vps" }) }, { cwd: "/work/ws-a/Source", on: null });
  assert.deepEqual({ ...px.activeTarget(spaceRemote, { cwd: "/work/prev", on: null }) }, { cwd: "/srv/ws-vps", on: "vps" });
});

test("GPUI panel.js: switching Herdr spaces on the same host does NOT reload or reset state, while updating activeWsId", async () => {
  const localTree = {
    workspaces: [
      {
        workspace_id: "ws-combat", name: "agent-combat", p4client: "dev_combat", role: "worker",
        root_path: "/work/agent-combat", opened_total: 1,
        changelists: [{
          change: "501", kind: "work", description: "Dash tuning", shelved: false,
          files: [{ depot_path: "//depot/Game/Combat.cpp", rel_path: "Game/Combat.cpp", action: "edit", overlaps: ["dev_audio"] }],
        }],
      },
      {
        workspace_id: "ws-audio", name: "agent-audio", p4client: "dev_audio", role: "worker",
        root_path: "/work/agent-audio", opened_total: 1,
        changelists: [{
          change: "502", kind: "work", description: "SFX mix", shelved: false,
          files: [{ depot_path: "//depot/Game/Audio.cpp", rel_path: "Game/Audio.cpp", action: "edit", overlaps: [] }],
        }],
      },
    ],
    active_overlaps: [{ depot_path: "//depot/Game/Combat.cpp", primary_client: "dev_combat", conflicting_client: "dev_audio" }],
    pending_approvals: [],
  };
  const remoteTree = {
    workspaces: [
      {
        workspace_id: "ws-vps", name: "vps-worker", p4client: "vps_client", role: "worker",
        root_path: "/srv/vps-worker", opened_total: 1,
        changelists: [{
          change: "900", kind: "work", description: "Remote build", shelved: false,
          files: [{ depot_path: "//depot/Game/Server.cpp", rel_path: "Game/Server.cpp", action: "edit", overlaps: [] }],
        }],
      },
    ],
    active_overlaps: [],
    pending_approvals: [],
  };

  const makeSpaces = (activeId) => [
    { id: "sp-combat", active: activeId === "sp-combat", folder: "/work/agent-combat", tabs: [{ id: "t1", active: true }] },
    { id: "sp-audio", active: activeId === "sp-audio", folder: "/work/agent-audio", tabs: [{ id: "t2", active: true }] },
    { id: "sp-scratch", active: activeId === "sp-scratch", folder: null, tabs: [{ id: "t3", active: true }] },
    { id: "sp-vps", active: activeId === "sp-vps", machine: "vps", folder: "/srv/vps-worker", tabs: [{ id: "t4", active: true }] },
  ];

  const env = loadPanelModule({
    spaces: makeSpaces("sp-combat"),
    fetchTree: async (target) => (target.on === "vps" ? remoteTree : localTree),
  });
  const pendingTasks = [];
  let trackSpawns = false;
  const cx = {
    focus_handle: () => ({ focus() {} }),
    timer: { every() {} },
    spawn(fn) {
      const p = fn(cx);
      if (trackSpawns) pendingTasks.push(p);
    },
    notify() { cx.notifies++; },
    stop_propagation() {},
    notifies: 0,
  };
  const flush = async () => {
    while (pendingTasks.length) {
      const batch = pendingTasks.splice(0);
      await Promise.all(batch);
    }
  };

  const panel = new env.Panel();
  panel.init(cx);
  trackSpawns = true;
  panel.tick(cx, false);
  await flush();

  // Initial load populated local tree, activeWsId matched sp-combat, auto-selected first file
  assert.equal(env.treeFetches.length, 1);
  assert.equal(panel.host, "");
  assert.equal(panel.loaded, true);
  assert.equal(panel.activeWsId, "ws-combat");
  assert.equal(panel.selKey, "ws-combat\0//depot/Game/Combat.cpp");

  // User sets a filter and opens alerts strip
  panel.toggleStatusFilter("overlaps", cx);
  panel.alertsOpen = true;
  assert.equal(env.storage.get("px-sidecar-filters:local"), JSON.stringify({ ws: [], kind: [], status: ["overlaps"], action: [] }));

  // Switch to another local Herdr workspace (sp-audio): ZERO reload, ZERO state loss, activeWsId moves to ws-audio
  env.setSpaces(makeSpaces("sp-audio"));
  panel.tick(cx, false);
  await flush();

  assert.equal(env.treeFetches.length, 1, "same-host space switch must NOT trigger fetchTree reload");
  assert.equal(panel.loaded, true);
  assert.equal(panel.tree, localTree);
  assert.equal(panel.activeWsId, "ws-audio");
  assert.equal(panel.space, "sp-audio");
  assert.equal(panel.selKey, "ws-combat\0//depot/Game/Combat.cpp", "selected file must be preserved across same-host switch");
  assert.equal(panel.statusFilter.has("overlaps"), true, "active filters must be preserved across same-host switch");
  assert.equal(panel.alertsOpen, true, "alertsOpen state must be preserved across same-host switch");
  assert.equal(env.sharedState.get("perforce-sidecar.selection").byHost[""].depot, "//depot/Game/Combat.cpp");

  // Switch to an empty/scratch local space (no cwd/folder): still NO reload, NO error, activeWsId clears cleanly
  env.setSpaces(makeSpaces("sp-scratch"));
  panel.tick(cx, false);
  await flush();

  assert.equal(env.treeFetches.length, 1, "scratch space on same host must NOT reload");
  assert.equal(panel.loaded, true);
  assert.equal(panel.error, null);
  assert.equal(panel.activeWsId, null);
  assert.equal(panel.selKey, "ws-combat\0//depot/Game/Combat.cpp");

  // Switch to a DIFFERENT machine (remote "vps"): SHOULD reset, switch host, load vps filters, and fetchTree on vps
  env.setSpaces(makeSpaces("sp-vps"));
  panel.tick(cx, false);
  await flush();

  assert.equal(env.treeFetches.length, 2, "cross-host space switch MUST fetchTree for the new machine");
  assert.equal(env.treeFetches[1].target.on, "vps");
  assert.equal(panel.host, "vps");
  assert.equal(panel.activeWsId, "ws-vps");
  assert.equal(panel.statusFilter.size, 0, "remote host starts with its own isolated filter bucket");
  assert.equal(panel.selKey, "ws-vps\0//depot/Game/Server.cpp");

  // Switch back to local space: restores local filter bucket from px-sidecar-filters:local and fetches local tree
  env.setSpaces(makeSpaces("sp-combat"));
  panel.tick(cx, false);
  await flush();

  assert.equal(env.treeFetches.length, 3);
  assert.equal(panel.host, "");
  assert.equal(panel.activeWsId, "ws-combat");
  assert.equal(panel.statusFilter.has("overlaps"), true, "returning to local host restores local filters");
});

test("GPUI diff.js: wide diff pane follows host-scoped selection across space switches and isolates hosts", () => {
  const sharedState = new Map();
  const spacesList = [
    { id: "sp-a", active: true, tabs: [{ id: "ta", active: true }] },
    { id: "sp-b", active: false, tabs: [{ id: "tb", active: true }] },
    { id: "sp-vps", active: false, machine: "vps", tabs: [{ id: "tv", active: true }] },
  ];

  const diffA = loadDiffModule({ sharedState, spaces: spacesList, props: { view: "diff", space: "sp-a" } });
  const diffB = loadDiffModule({ sharedState, spaces: spacesList, props: { view: "diff", space: "sp-b", on: null } });
  const diffVps = loadDiffModule({ sharedState, spaces: spacesList, props: { view: "diff", space: "sp-vps", on: "vps" } });

  const paneA = new diffA.DiffPane();
  const paneB = new diffB.DiffPane();
  const paneVps = new diffVps.DiffPane();

  // Host-scoped selection written from sp-a is immediately visible to wide diff pane in sp-b (same host)
  sharedState.set("perforce-sidecar.selection", {
    byHost: {
      "": { workspaceId: "ws-1", depot: "//depot/Game/Combat.cpp", on: null },
      vps: { workspaceId: "ws-vps", depot: "//depot/Game/Server.cpp", on: "vps" },
    },
    "sp-a": { workspaceId: "ws-1", depot: "//depot/Game/Combat.cpp", on: null },
  });

  assert.equal(paneA.target().depot, "//depot/Game/Combat.cpp");
  assert.equal(paneB.target().depot, "//depot/Game/Combat.cpp");
  assert.equal(paneVps.target().depot, "//depot/Game/Server.cpp");

  // Clearing local host selection clears both sp-a and sp-b panes without affecting vps
  sharedState.set("perforce-sidecar.selection", {
    byHost: { "": null, vps: { workspaceId: "ws-vps", depot: "//depot/Game/Server.cpp", on: "vps" } },
    "sp-a": { workspaceId: "ws-1", depot: "//depot/Game/Combat.cpp", on: null },
  });
  assert.equal(paneA.target(), null);
  assert.equal(paneB.target(), null);
  assert.equal(paneVps.target().depot, "//depot/Game/Server.cpp");

  // Legacy space-keyed selection still works when byHost is absent
  sharedState.set("perforce-sidecar.selection", {
    "sp-a": { workspaceId: "ws-1", depot: "//depot/Game/Legacy.cpp", on: null },
  });
  assert.equal(paneA.target().depot, "//depot/Game/Legacy.cpp");
  assert.equal(paneB.target(), null);
});

/* -------------------------------------------------------------------------- */
/* 12. recent.js Pure Unit Suite (Address Parsing, Latching, Turns, Labels)   */
/* -------------------------------------------------------------------------- */

test("recent.js: parseTerminalAddr parses local, remote <machine>/tN, and rejects malformed inputs", () => {
  assert.deepEqual(Recent.parseTerminalAddr("t7"), { full: "t7", on: null, localId: "t7" });
  assert.deepEqual(Recent.parseTerminalAddr("t7", "vps"), { full: "t7", on: "vps", localId: "t7" });
  assert.deepEqual(Recent.parseTerminalAddr("vps/t7"), { full: "vps/t7", on: "vps", localId: "t7" });
  assert.deepEqual(Recent.parseTerminalAddr(" vps / t7 "), { full: "vps/t7", on: "vps", localId: "t7" });
  assert.deepEqual(Recent.parseTerminalAddr("/t7", "vps"), { full: "t7", on: "vps", localId: "t7" });

  assert.equal(Recent.parseTerminalAddr(null), null);
  assert.equal(Recent.parseTerminalAddr(undefined), null);
  assert.equal(Recent.parseTerminalAddr(""), null);
  assert.equal(Recent.parseTerminalAddr("   "), null);
  assert.equal(Recent.parseTerminalAddr("vps/"), null);
  assert.equal(Recent.parseTerminalAddr("/"), null);
});

test("recent.js: normalizeTerminalRecord handles string/object status, blocked child records, and foreground.cwd", () => {
  // String status + foreground.cwd overriding cwd
  const recStr = Recent.normalizeTerminalRecord({
    id: "t3",
    name: "Claude",
    agent: "claude",
    status: "working",
    turn: 4.8,
    status_ms: 1700000005000,
    cwd: "/work/outer",
    foreground: { cwd: "/work/ws-1/src", name: "node" },
  });
  assert.equal(recStr.full, "t3");
  assert.equal(recStr.on, null);
  assert.equal(recStr.localId, "t3");
  assert.equal(recStr.status, "working");
  assert.equal(recStr.turn, 4);
  assert.equal(recStr.statusMs, 1700000005000);
  assert.equal(recStr.reported, true);
  assert.equal(recStr.cwd, "/work/ws-1/src");
  assert.equal(recStr.agent, "claude");

  // Object status with state & app + remote address
  const recObj = Recent.normalizeTerminalRecord({
    address: "vps/t7",
    status: { state: "done", app: "codex" },
    turn: -2,
    cwd: "/srv/repo",
  });
  assert.equal(recObj.full, "vps/t7");
  assert.equal(recObj.on, "vps");
  assert.equal(recObj.localId, "t7");
  assert.equal(recObj.status, "done");
  assert.equal(recObj.agent, "codex");
  assert.equal(recObj.turn, 0);
  assert.equal(recObj.reported, true);

  // Blocked child record in array, plain object, and Map forms
  const recBlockedArr = Recent.normalizeTerminalRecord({
    id: "t9",
    records: [{ state: "idle" }, { state: "blocked", app: "claude-code" }],
  });
  assert.equal(recBlockedArr.status, "blocked");
  assert.equal(recBlockedArr.agent, "claude-code");
  assert.equal(recBlockedArr.reported, true);

  const recBlockedObj = Recent.normalizeTerminalRecord({
    id: "t10",
    records: { child1: { state: "blocked", app: "aider" } },
  });
  assert.equal(recBlockedObj.status, "blocked");
  assert.equal(recBlockedObj.agent, "aider");

  const recBlockedMap = Recent.normalizeTerminalRecord({
    id: "t11",
    records: new Map([["c1", { state: "blocked", app: "amp" }]]),
  });
  assert.equal(recBlockedMap.status, "blocked");
  assert.equal(recBlockedMap.agent, "amp");

  // Non-reporting plain shell & invalid records
  const shell = Recent.normalizeTerminalRecord({ id: "t1", name: "zsh", cwd: "/tmp" });
  assert.equal(shell.status, null);
  assert.equal(shell.reported, false);
  assert.equal(Recent.normalizeTerminalRecord(null), null);
  assert.equal(Recent.normalizeTerminalRecord({ name: "no-id" }), null);
});

test("recent.js: matchWorkspaceForCwd picks deepest match for POSIX and Windows paths", () => {
  const posixWs = [
    { workspace_id: "ws-root", root_path: "/work/repo" },
    { workspace_id: "ws-sub", root_path: "/work/repo/sub" },
  ];
  assert.equal(Recent.matchWorkspaceForCwd("/work/repo/sub/file.cpp", posixWs)?.workspace_id, "ws-sub");
  assert.equal(Recent.matchWorkspaceForCwd("/work/repo/other/a.h", posixWs)?.workspace_id, "ws-root");
  assert.equal(Recent.matchWorkspaceForCwd("/work/repo2/file.cpp", posixWs), null);
  assert.equal(Recent.matchWorkspaceForCwd(null, posixWs), null);

  const winWs = [
    { workspace_id: "ws-win-root", root_path: "C:\\Dev\\Game\\" },
    { workspace_id: "ws-win-sub", root_path: "c:/dev/game/plugins" },
  ];
  assert.equal(Recent.matchWorkspaceForCwd("C:/Dev/Game/Plugins/AI", winWs)?.workspace_id, "ws-win-sub");
  assert.equal(Recent.matchWorkspaceForCwd("c:\\dev\\game\\source", winWs)?.workspace_id, "ws-win-root");
  assert.equal(Recent.matchWorkspaceForCwd("C:\\Dev\\Game2\\source", winWs), null);
});

test("recent.js: resolveActiveAgent smart latching, null focus, workspace_id matching, and remote host isolation", () => {
  const workspaces = [
    { workspace_id: "ws-combat", name: "agent-combat", root_path: "/work/agent-combat" },
    { workspace_id: "ws-vps", name: "vps-worker", root_path: "/srv/vps-worker" },
  ];
  const localSpace = { id: "sp-local", machine: null, tabs: [{ id: "tab-1", active: true }] };
  const vpsSpace = { id: "sp-vps", machine: "vps", tabs: [{ id: "tab-v", active: true }] };

  const localTerminals = [
    { id: "t1", agent: "claude", status: "working", turn: 2, cwd: "/work/agent-combat/Source" },
    { id: "t2", name: "zsh", cwd: "/work/agent-combat" }, // non-reporting shell in P4 workspace
    { id: "t3", agent: "codex", status: "done", turn: 5, cwd: "/work/agent-combat" },
    { id: "vps/t7", on: "vps", agent: "claude", status: "working", turn: 9, cwd: "/srv/vps-worker" },
    { id: "t-dead", agent: "claude", status: "done", state: "finished", cwd: "/work/agent-combat" },
  ];
  const localPanes = [
    { pane: "p1", tab: "tab-1", terminal: "t1", cwd: "/work/agent-combat/Source" },
    { pane: "p2", tab: "tab-1", terminal: "t2", cwd: "/work/agent-combat" },
    { pane: "p3", tab: "tab-1", terminal: "t3", cwd: "/work/agent-combat" },
  ];

  // Focusing reporting agent selects it and binds workspace_id from px tree workspaces
  const first = Recent.resolveActiveAgent({
    focused: { terminal: "t1" },
    activeSpace: localSpace,
    panes: localPanes,
    terminals: localTerminals,
    workspaces,
  });
  assert.equal(first.full, "t1");
  assert.equal(first.workspaceId, "ws-combat");
  assert.equal(first.workspaceName, "agent-combat");
  assert.equal(first.status, "working");

  // Smart latching: focusing a non-reporting shell (t2) does NOT clobber live reporting prevAgent (t1)
  const latchedOnShell = Recent.resolveActiveAgent({
    focused: { terminal: "t2" },
    activeSpace: localSpace,
    panes: localPanes,
    terminals: localTerminals,
    workspaces,
    prevAgent: first,
  });
  assert.equal(latchedOnShell.full, "t1");

  // Null focus (clicking into P4 Sidecar or diff pane) keeps prevAgent latched
  const latchedOnNullFocus = Recent.resolveActiveAgent({
    focused: { space: "sp-local", pane: null, terminal: null },
    activeSpace: localSpace,
    panes: localPanes,
    terminals: localTerminals,
    workspaces,
    prevAgent: first,
  });
  assert.equal(latchedOnNullFocus.full, "t1");

  // Focusing another reporting agent (t3) switches immediately
  const switched = Recent.resolveActiveAgent({
    focused: { terminal: "t3" },
    activeSpace: localSpace,
    panes: localPanes,
    terminals: localTerminals,
    workspaces,
    prevAgent: first,
  });
  assert.equal(switched.full, "t3");

  // Remote host isolation: local space never picks vps/t7; vps space only sees vps/t7 with localId "t7"
  const onlyRemote = Recent.resolveActiveAgent({
    focused: { terminal: "vps/t7" },
    activeSpace: localSpace,
    panes: [],
    terminals: [{ id: "vps/t7", on: "vps", agent: "claude", status: "working", cwd: "/srv/vps-worker" }],
    workspaces,
  });
  assert.equal(onlyRemote, null);

  const remotePick = Recent.resolveActiveAgent({
    focused: { terminal: "vps/t7" },
    activeSpace: vpsSpace,
    panes: [{ pane: "pv", tab: "tab-v", terminal: "vps/t7", cwd: "/srv/vps-worker" }],
    terminals: localTerminals,
    workspaces,
  });
  assert.equal(remotePick.full, "vps/t7");
  assert.equal(remotePick.on, "vps");
  assert.equal(remotePick.localId, "t7");
  assert.equal(remotePick.workspaceId, "ws-vps");
});

test("recent.js: listHostAgents orders reporting+ws, reporting, then ws-only and isolates hosts", () => {
  const workspaces = [{ workspace_id: "ws-1", name: "ws-1", root_path: "/work/ws-1" }];
  const terminals = [
    { id: "t-shell-out", name: "zsh", cwd: "/tmp" }, // excluded (neither reporting nor in ws)
    { id: "t-shell-ws", name: "zsh", cwd: "/work/ws-1" }, // tier 2
    { id: "t-rep-out", agent: "codex", status: "done", cwd: "/tmp" }, // tier 1
    { id: "t-rep-ws", agent: "claude", status: "working", cwd: "/work/ws-1/src" }, // tier 0
    { id: "vps/t9", on: "vps", agent: "claude", status: "working", cwd: "/work/ws-1" }, // other host
    { id: "t-finished", agent: "claude", status: "done", state: "finished", cwd: "/work/ws-1" }, // finished
  ];

  const list = Recent.listHostAgents({
    activeSpace: { id: "sp-1", machine: null },
    terminals,
    workspaces,
  });
  assert.deepEqual(list.map((a) => a.full), ["t-rep-ws", "t-rep-out", "t-shell-ws"]);
});

test("recent.js: detectTurnTransitions suppresses initial state, emits start/end, and filters by workspace_id", () => {
  const workspaces = [
    { workspace_id: "ws-1", root_path: "/work/ws-1" },
    { workspace_id: "ws-vps", root_path: "/srv/ws-vps" },
  ];

  // 1) Initial observation must emit 0 transitions
  const step1 = Recent.detectTurnTransitions(
    new Map(),
    [
      { id: "t1", agent: "claude", status: "idle", turn: 1, cwd: "/work/ws-1" },
      { id: "t-unmatched", agent: "claude", status: "idle", turn: 1, cwd: "/tmp/scratch" },
      { id: "vps/t7", on: "vps", agent: "codex", status: "working", turn: 3, cwd: "/srv/ws-vps" },
    ],
    workspaces,
  );
  assert.equal(step1.transitions.length, 0);
  assert.equal(step1.nextMap.size, 3);

  // 2) t1 starts working; t-unmatched starts working (filtered out); vps/t7 finishes turn 3 -> 4; t-new appears
  const step2 = Recent.detectTurnTransitions(
    step1.nextMap,
    [
      { id: "t1", agent: "claude", status: "working", turn: 1, cwd: "/work/ws-1" },
      { id: "t-unmatched", agent: "claude", status: "working", turn: 1, cwd: "/tmp/scratch" },
      { id: "vps/t7", on: "vps", agent: "codex", status: "done", turn: 4, cwd: "/srv/ws-vps" },
      { id: "t-new", agent: "claude", status: "working", turn: 1, cwd: "/work/ws-1" }, // newly seen -> suppressed
    ],
    workspaces,
  );
  assert.equal(step2.transitions.length, 2);
  assert.deepEqual(
    step2.transitions.map((tr) => ({
      host: tr.host,
      localId: tr.localId,
      event: tr.event,
      turn: tr.turn,
      state: tr.state,
      workspaceId: tr.workspaceId,
    })),
    [
      { host: null, localId: "t1", event: "start", turn: 1, state: "working", workspaceId: "ws-1" },
      { host: "vps", localId: "t7", event: "end", turn: 4, state: "done", workspaceId: "ws-vps" },
    ],
  );

  // 3) includeUnmatched option allows transitions outside registered workspaces
  const step3 = Recent.detectTurnTransitions(
    step2.nextMap,
    [{ id: "t-unmatched", agent: "claude", status: "done", turn: 2, cwd: "/tmp/scratch" }],
    workspaces,
    { includeUnmatched: true },
  );
  assert.equal(step3.transitions.length, 1);
  assert.equal(step3.transitions[0].event, "end");
  assert.equal(step3.transitions[0].workspaceId, null);
});

test("recent.js: formatRelativeTime, windowDurationMs, and formatBasisLabel formatting", () => {
  const now = 1_700_000_000_000;
  assert.equal(Recent.formatRelativeTime(now - 2_000, now), "just now");
  assert.equal(Recent.formatRelativeTime(now + 5_000, now), "just now");
  assert.equal(Recent.formatRelativeTime(now - 12_000, now), "12s ago");
  assert.equal(Recent.formatRelativeTime(now - 4 * 60_000, now), "4m ago");
  assert.equal(Recent.formatRelativeTime(now - 2 * 3_600_000, now), "2h ago");
  assert.equal(Recent.formatRelativeTime(now - 3 * 86_400_000, now), "3d ago");
  assert.equal(Recent.formatRelativeTime(null, now), "");
  assert.equal(Recent.formatRelativeTime(0, now), "");
  assert.equal(Recent.formatRelativeTime(false, now), "");

  assert.equal(Recent.windowDurationMs("5m"), 300_000);
  assert.equal(Recent.windowDurationMs("15m"), 900_000);
  assert.equal(Recent.windowDurationMs("1h"), 3_600_000);
  assert.equal(Recent.windowDurationMs("last-turn"), null);
  assert.equal(Recent.windowDurationMs("all"), null);
  assert.equal(Recent.windowDurationMs(null), null);

  assert.equal(Recent.formatBasisLabel(null), "P4 Have");
  assert.equal(Recent.formatBasisLabel("p4_have"), "P4 Have");
  assert.equal(Recent.formatBasisLabel("live"), "Live");
  assert.equal(Recent.formatBasisLabel("last-turn"), "Last Turn");
  assert.equal(Recent.formatBasisLabel("15m"), "Last 15m");
  assert.equal(Recent.formatBasisLabel("turn:4"), "Turn #4");
  assert.equal(Recent.formatBasisLabel({ kind: "turn", turn: 4 }), "Turn #4");
  assert.equal(Recent.formatBasisLabel({ kind: "turn", live: true }), "Live");
  assert.equal(Recent.formatBasisLabel({ kind: "window", window_ms: 900_000 }), "Last 15m");
  assert.equal(Recent.formatBasisLabel({ label: "Custom Basis" }), "Custom Basis");
});

/* -------------------------------------------------------------------------- */
/* 13. px.js CLI Argument Construction Tests (recent, checkpoint, file-diff)  */
/* -------------------------------------------------------------------------- */

test("GPUI px.js: fetchRecent, sendCheckpoint, and fetchFileDiff build exact CLI args and preserve 5-arg compat", async () => {
  const calls = [];
  const px = loadPxModule({
    exec: async (cmd, args, opts) => {
      calls.push({ cmd, args: Array.from(args), opts: { ...opts } });
      return { code: 0, stdout: JSON.stringify({ ok: true }), stderr: "" };
    },
  });

  // fetchRecent minimal & full options (including turnId: 0)
  await px.fetchRecent({ cwd: "/work/ws-1", on: null });
  await px.fetchRecent(
    { cwd: "/srv/ws-vps", on: "vps" },
    { terminal: "t7", workspace: "ws-vps", window: "last-turn", turnId: 42 },
  );
  await px.fetchRecent({ cwd: "/work/ws-1", on: null }, { turnId: 0 });

  assert.deepEqual(calls[0], {
    cmd: "px",
    args: ["recent", "--json"],
    opts: { cwd: "/work/ws-1", on: null },
  });
  assert.deepEqual(calls[1], {
    cmd: "px",
    args: ["recent", "--terminal", "t7", "--workspace", "ws-vps", "--window", "last-turn", "--turn-id", "42", "--json"],
    opts: { cwd: "/srv/ws-vps", on: "vps" },
  });
  assert.deepEqual(calls[2].args, ["recent", "--turn-id", "0", "--json"]);

  // sendCheckpoint minimal & full options
  await px.sendCheckpoint({ cwd: "/work/ws-1", on: null });
  await px.sendCheckpoint(
    { cwd: "/srv/ws-vps", on: "vps" },
    { terminal: "t7", event: "end", turn: 5, state: "done", agent: "claude", cwd: "/srv/ws-vps" },
  );

  assert.deepEqual(calls[3], {
    cmd: "px",
    args: ["checkpoint", "--event", "tick", "--turn", "0", "--json"],
    opts: { cwd: "/work/ws-1", on: null },
  });
  assert.deepEqual(calls[4], {
    cmd: "px",
    args: [
      "checkpoint",
      "--terminal", "t7",
      "--event", "end",
      "--turn", "5",
      "--state", "done",
      "--agent", "claude",
      "--cwd", "/srv/ws-vps",
      "--json",
    ],
    opts: { cwd: "/srv/ws-vps", on: "vps" },
  });

  // fetchFileDiff: 5-arg backwards compatibility
  await px.fetchFileDiff({ cwd: "/work/ws-1", on: null }, "ws-1", "//depot/Game/A.cpp");
  await px.fetchFileDiff({ cwd: "/work/ws-1", on: null }, "ws-1", "//depot/Game/A.cpp", 5000, "401");
  assert.deepEqual(calls[5].args, [
    "file-diff", "--workspace", "ws-1", "--depot", "//depot/Game/A.cpp", "--limit", "1500", "--json",
  ]);
  assert.deepEqual(calls[6].args, [
    "file-diff", "--workspace", "ws-1", "--depot", "//depot/Game/A.cpp", "--limit", "5000", "--shelved", "401", "--json",
  ]);

  // fetchFileDiff: 6-arg basis with sinceTurn (opened file) and sinceMs (unopened file with depot: null)
  await px.fetchFileDiff(
    { cwd: "/work/ws-1", on: null },
    "ws-1",
    "//depot/Game/A.cpp",
    1500,
    null,
    { sinceTurn: 9, sinceMs: 1700000000000, relPath: "Game/A.cpp" },
  );
  await px.fetchFileDiff(
    { cwd: "/work/ws-1", on: null },
    "ws-1",
    null,
    1500,
    null,
    { sinceMs: 1700000000000, relPath: "Notes/scratch.md" },
  );
  assert.deepEqual(calls[7].args, [
    "file-diff", "--workspace", "ws-1", "--depot", "//depot/Game/A.cpp",
    "--rel-path", "Game/A.cpp", "--limit", "1500", "--since-turn", "9", "--json",
  ]);
  assert.deepEqual(calls[8].args, [
    "file-diff", "--workspace", "ws-1",
    "--rel-path", "Notes/scratch.md", "--limit", "1500", "--since-ms", "1700000000000", "--json",
  ]);
});

/* -------------------------------------------------------------------------- */
/* 14. GPUI panel.js Recent & Last-Turn Behavioral Tests                      */
/* -------------------------------------------------------------------------- */

function makeTestCx() {
  const pending = [];
  const cx = {
    trackSpawns: true,
    notifies: 0,
    stopped: 0,
    focus_handle: () => ({ focus() {} }),
    timer: { every() {} },
    spawn(fn) {
      const p = fn(cx);
      if (cx.trackSpawns && p && typeof p.then === "function") pending.push(p);
    },
    notify() { cx.notifies++; },
    stop_propagation() { cx.stopped++; },
    async flush() {
      while (pending.length) {
        const batch = pending.splice(0);
        await Promise.all(batch);
      }
    },
  };
  return cx;
}

test("GPUI panel.js: background turn checkpointing while hidden, deduplication, remote <machine>/ stripping, and end->refreshRecent", async () => {
  const sharedState = new Map();
  const env = loadPanelModule({
    sharedState,
    spaces: [{ id: "sp-vps", active: true, machine: "vps", folder: "/srv/vps-worker", tabs: [{ id: "tv", active: true }] }],
    panes: [{ pane: "pv", tab: "tv", terminal: "vps/t7", cwd: "/srv/vps-worker" }],
    focused: { space: "sp-vps", pane: "pv", terminal: "vps/t7", cwd: "/srv/vps-worker" },
    layout: { id: "perforce-sidecar", hidden: true, type: "block", content: { mod: "perforce-sidecar" } },
    terminals: [{ id: "vps/t7", on: "vps", agent: "claude", status: "idle", turn: 1, cwd: "/srv/vps-worker" }],
  });
  const cx = makeTestCx();
  cx.trackSpawns = false;
  const panel = new env.Panel();
  panel.init(cx);
  cx.trackSpawns = true;

  panel.tree = {
    workspaces: [{ workspace_id: "ws-vps", name: "vps-worker", p4client: "vps_client", root_path: "/srv/vps-worker", changelists: [] }],
    active_overlaps: [],
    pending_approvals: [],
  };

  // Initial observation while hidden: 0 checkpoints, 0 tree fetches
  assert.equal(panel.isShown(), false);
  panel.tick(cx, false);
  await cx.flush();
  assert.equal(env.checkpoints.length, 0);
  assert.equal(env.treeFetches.length, 0);

  // Transition to working while STILL hidden: sends start checkpoint with stripped localId "t7"
  env.setTerminals([{ id: "vps/t7", on: "vps", agent: "claude", status: "working", turn: 1, cwd: "/srv/vps-worker" }]);
  panel.tick(cx, false);
  await cx.flush();
  assert.equal(env.treeFetches.length, 0, "hidden panel must not fetch tree");
  assert.equal(env.checkpoints.length, 1, "background checkpointing must run when !panel.isShown()");
  assert.deepEqual(env.checkpoints[0].target, { cwd: "/srv/vps-worker", on: "vps" });
  assert.equal(env.checkpoints[0].opts.terminal, "t7", "must strip <machine>/ prefix for remote terminal");
  assert.equal(env.checkpoints[0].opts.event, "start");
  assert.equal(env.checkpoints[0].opts.turn, 1);
  assert.ok(sharedState.get("perforce-sidecar.last-checkpoint")["vps|t7|start|1"]);

  // Deduplication: replaying the exact same transition with same sharedState must NOT send a duplicate checkpoint
  panel.termSnapshotMap = new Map([["vps/t7", { status: "idle", turn: 1, cwd: "/srv/vps-worker", agent: "claude" }]]);
  panel.tick(cx, false);
  await cx.flush();
  assert.equal(env.checkpoints.length, 1, "dedup key in shared('perforce-sidecar.last-checkpoint') must prevent duplicate sends");

  // Show panel in last-turn mode with activeAgent = vps/t7; end transition triggers immediate refreshRecent
  env.setLayout({ id: "perforce-sidecar", hidden: false, type: "block", content: { mod: "perforce-sidecar" } });
  panel.host = "vps";
  panel.target = { cwd: "/srv/vps-worker", on: "vps" };
  panel.loaded = true;
  panel.visible = true;
  panel.lastPoll = Date.now();
  panel.lastRecentPoll = Date.now();
  panel.recentMode = "last-turn";
  panel.recentData = { files: [], available_turns: [], turn: null };
  panel.activeAgent = { full: "vps/t7", localId: "t7", on: "vps", workspaceId: "ws-vps", status: "working", turn: 1 };

  const beforeRecent = env.recentFetches.length;
  env.setTerminals([{ id: "vps/t7", on: "vps", agent: "claude", status: "done", turn: 2, cwd: "/srv/vps-worker" }]);
  panel.tick(cx, false);
  await cx.flush();

  assert.equal(env.checkpoints.length, 2);
  assert.equal(env.checkpoints[1].opts.event, "end");
  assert.equal(env.checkpoints[1].opts.terminal, "t7");
  assert.equal(env.checkpoints[1].opts.turn, 2);
  assert.ok(
    env.recentFetches.length > beforeRecent,
    "completed 'end' checkpoint for activeAgent in recent mode must trigger immediate refreshRecent",
  );
});

test("GPUI panel.js: t mode toggle, ,/. turn stepping, d basis toggle, two-stage Esc, and unopened rf: selection", async () => {
  const turns = [
    { id: 30, logical_turn: 3, status: "done", is_live: false, file_count: 2 },
    { id: 20, logical_turn: 2, status: "done", is_live: false, file_count: 1 },
    { id: 10, logical_turn: 1, status: "done", is_live: false, file_count: 1 },
  ];
  const recentByTurn = {
    30: {
      turn: turns[0],
      available_turns: turns,
      files: [
        {
          workspace_id: "ws-1",
          workspace_name: "agent-combat",
          p4client: "dev_combat",
          depot_path: "//depot/Game/Combat.cpp",
          rel_path: "Game/Combat.cpp",
          action: "edit",
          is_opened: true,
          added: 4,
          deleted: 1,
        },
        {
          workspace_id: "ws-1",
          workspace_name: "agent-combat",
          p4client: "dev_combat",
          depot_path: null,
          rel_path: "Notes/scratch.md",
          action: "add",
          is_opened: false,
          added: 10,
          deleted: 0,
        },
      ],
    },
    20: { turn: turns[1], available_turns: turns, files: [] },
    10: { turn: turns[2], available_turns: turns, files: [] },
  };

  const env = loadPanelModule({
    spaces: [{ id: "sp-1", active: true, folder: "/work/ws-1", tabs: [{ id: "t1", active: true }] }],
    panes: [{ pane: "p1", tab: "t1", terminal: "t1", cwd: "/work/ws-1" }],
    focused: { space: "sp-1", pane: "p1", terminal: "t1", cwd: "/work/ws-1" },
    terminals: [{ id: "t1", agent: "claude", status: "done", turn: 3, cwd: "/work/ws-1" }],
    fetchRecent: async (_target, opts) => recentByTurn[opts.turnId ?? 30],
  });
  const cx = makeTestCx();
  cx.trackSpawns = false;
  const panel = new env.Panel();
  panel.init(cx);
  cx.trackSpawns = true;

  panel.host = "";
  panel.space = "sp-1";
  panel.target = { cwd: "/work/ws-1", on: null };
  panel.loaded = true;
  panel.tree = {
    workspaces: [{
      workspace_id: "ws-1", name: "agent-combat", p4client: "dev_combat", role: "worker", root_path: "/work/ws-1", opened_total: 1,
      changelists: [{
        change: "501", kind: "work", description: "Dash", shelved: false,
        files: [{ depot_path: "//depot/Game/Combat.cpp", rel_path: "Game/Combat.cpp", action: "edit", overlaps: [] }],
      }],
    }],
    active_overlaps: [],
    pending_approvals: [],
  };
  panel.rebuild();
  panel.activeWsId = "ws-1";
  panel.activeAgent = { full: "t1", localId: "t1", on: null, workspaceId: "ws-1", status: "done", turn: 3 };

  // `t` toggles "all" -> "last-turn"
  panel.key({ key: "t" }, cx);
  await cx.flush();
  assert.equal(panel.recentMode, "last-turn");
  assert.equal(env.storage.get("px-sidecar-recent-mode:local"), "last-turn");
  assert.equal(panel.recentRows.length, 2);

  // Selecting an unopened (`rf:`) file calls fetchFileDiff with { sinceTurn, relPath } and depot: null
  panel.itemClick("rf:ws-1\0Notes/scratch.md", cx);
  await cx.flush();
  assert.equal(panel.selKey, "rf:ws-1\0Notes/scratch.md");
  const unopenedDiff = env.diffLoads.at(-1);
  assert.equal(unopenedDiff.wsId, "ws-1");
  assert.equal(unopenedDiff.depot, null);
  assert.deepEqual(unopenedDiff.basis, { sinceTurn: 30, sinceMs: null, relPath: "Notes/scratch.md" });

  // Verify shared("perforce-sidecar.selection") has isOpened: false + diffBasis
  const selShared = env.sharedState.get("perforce-sidecar.selection").byHost[""];
  assert.equal(selShared.isOpened, false);
  assert.equal(selShared.depot, null);
  assert.equal(selShared.rel, "Notes/scratch.md");
  assert.deepEqual({ ...selShared.diffBasis }, {
    mode: "recent",
    turnId: 30,
    sinceMs: null,
    label: "Turn #3",
    relPath: "Notes/scratch.md",
  });

  // `d` toggles diff basis recent <-> p4_have (still passes relPath when depot is null)
  panel.key({ key: "d" }, cx);
  await cx.flush();
  assert.equal(panel.diffBasisMode, "p4_have");
  assert.equal(env.sharedState.get("perforce-sidecar.selection").byHost[""].diffBasis.mode, "p4_have");
  assert.equal(env.diffLoads.at(-1).depot, null);
  assert.deepEqual(env.diffLoads.at(-1).basis, { relPath: "Notes/scratch.md" });

  panel.key({ key: "d" }, cx);
  await cx.flush();
  assert.equal(panel.diffBasisMode, "recent");
  assert.deepEqual(env.diffLoads.at(-1).basis, { sinceTurn: 30, sinceMs: null, relPath: "Notes/scratch.md" });

  // `,` and `.` step through available_turns (newest-first: 30 -> 20 -> 10 -> clamp, then 10 -> 20 -> null)
  panel.key({ key: "," }, cx);
  await cx.flush();
  assert.equal(panel.recentTurnId, 20);
  assert.equal(env.recentFetches.at(-1).opts.turnId, 20);

  panel.key({ key: "," }, cx);
  await cx.flush();
  assert.equal(panel.recentTurnId, 10);
  assert.equal(env.recentFetches.at(-1).opts.turnId, 10);

  // Clamps at oldest turn
  const fetchCountAtOldest = env.recentFetches.length;
  panel.key({ key: "," }, cx);
  await cx.flush();
  assert.equal(panel.recentTurnId, 10);
  assert.equal(env.recentFetches.length, fetchCountAtOldest);

  panel.key({ key: "." }, cx);
  await cx.flush();
  assert.equal(panel.recentTurnId, 20);

  panel.key({ key: "." }, cx);
  await cx.flush();
  assert.equal(panel.recentTurnId, null, "stepping back to newest turn resets recentTurnId to null");
  assert.equal(env.recentFetches.at(-1).opts.turnId, null);

  // Two-stage Esc in recent mode: 1st closes inline diff, 2nd returns to "all"
  panel.itemClick("rf:ws-1\0Game/Combat.cpp", cx);
  await cx.flush();
  assert.equal(panel.selKey, "rf:ws-1\0Game/Combat.cpp");
  assert.equal(panel.recentMode, "last-turn");

  panel.key({ key: "escape" }, cx);
  assert.equal(panel.selKey, null, "1st Esc closes inline diff");
  assert.equal(panel.recentMode, "last-turn", "1st Esc stays in last-turn mode");

  panel.key({ key: "escape" }, cx);
  assert.equal(panel.recentMode, "all", "2nd Esc returns to 'all' mode");

  // `t` toggles back and forth cleanly
  panel.key({ key: "t" }, cx);
  assert.equal(panel.recentMode, "last-turn");
  panel.key({ key: "t" }, cx);
  assert.equal(panel.recentMode, "all");
});

test("GPUI panel.js: 0-edit turn empty state exposes jump-to-prior-editing-turn action", async () => {
  const env = loadPanelModule({
    fetchRecent: async (_target, opts) => ({
      turn: { id: opts.turnId ?? 40, logical_turn: opts.turnId === 25 ? 2 : 4, is_live: false, ended_at_ms: Date.now() - 10_000 },
      files: [],
      available_turns: [
        { id: 40, logical_turn: 4, file_count: 0 },
        { id: 30, logical_turn: 3, file_count: 0 },
        { id: 25, logical_turn: 2, file_count: 3 },
      ],
    }),
  });
  const cx = makeTestCx();
  cx.trackSpawns = false;
  const panel = new env.Panel();
  panel.init(cx);
  cx.trackSpawns = true;

  panel.host = "";
  panel.target = { cwd: "/work/ws-1", on: null };
  panel.loaded = true;
  panel.recentMode = "last-turn";
  panel.activeWsId = "ws-1";
  panel.recentData = {
    turn: { id: 40, logical_turn: 4, is_live: false, ended_at_ms: Date.now() - 10_000 },
    files: [],
    available_turns: [
      { id: 40, logical_turn: 4, file_count: 0 },
      { id: 30, logical_turn: 3, file_count: 0 },
      { id: 25, logical_turn: 2, file_count: 3 },
    ],
  };

  const tree = panel.renderRecentEmpty(FAKE_THEME);
  const allText = collectNodeText(tree).join(" ");
  assert.match(allText, /Turn #4 completed .* with no file edits/);

  const jumpBtn = findNodeById(tree, "px-recent-jump-turn");
  assert.ok(jumpBtn, "expected jump-to-prior-editing-turn button for 0-edit turn");
  assert.equal(collectNodeText(jumpBtn).join(""), "Jump to Turn #2 (3 files)");

  // Clicking the jump button selects Turn #2 (id 25) and triggers refreshRecent
  jumpBtn._onClick({}, cx);
  await cx.flush();
  assert.equal(panel.recentTurnId, 25);
  assert.equal(env.recentFetches.length, 1);
  assert.equal(env.recentFetches[0].opts.turnId, 25);

  // When no earlier turn has file_count > 0, fallback button steps to previous turn
  panel.recentTurnId = null;
  panel.recentData = {
    turn: { id: 40, logical_turn: 4, is_live: false, ended_at_ms: Date.now() - 10_000 },
    files: [],
    available_turns: [
      { id: 40, logical_turn: 4, file_count: 0 },
      { id: 30, logical_turn: 3, file_count: 0 },
    ],
  };
  const fallbackTree = panel.renderRecentEmpty(FAKE_THEME);
  assert.equal(findNodeById(fallbackTree, "px-recent-jump-turn"), null);
  const prevBtn = findNodeById(fallbackTree, "px-recent-prev-turn");
  assert.ok(prevBtn, "expected fallback inspect-previous-turn button");
  prevBtn._onClick({}, cx);
  await cx.flush();
  assert.equal(panel.recentTurnId, 30);
});

test("GPUI panel.js: same-host space switch updates both activeWsId and activeAgent without triggering fetchTree", async () => {
  const localTree = {
    workspaces: [
      {
        workspace_id: "ws-combat", name: "agent-combat", p4client: "dev_combat", role: "worker",
        root_path: "/work/agent-combat", opened_total: 1,
        changelists: [{
          change: "501", kind: "work", description: "Combat", shelved: false,
          files: [{ depot_path: "//depot/Game/Combat.cpp", rel_path: "Game/Combat.cpp", action: "edit", overlaps: [] }],
        }],
      },
      {
        workspace_id: "ws-audio", name: "agent-audio", p4client: "dev_audio", role: "worker",
        root_path: "/work/agent-audio", opened_total: 1,
        changelists: [{
          change: "502", kind: "work", description: "Audio", shelved: false,
          files: [{ depot_path: "//depot/Game/Audio.cpp", rel_path: "Game/Audio.cpp", action: "edit", overlaps: [] }],
        }],
      },
    ],
    active_overlaps: [],
    pending_approvals: [],
  };

  const makeSpaces = (activeId) => [
    { id: "sp-combat", active: activeId === "sp-combat", folder: "/work/agent-combat", tabs: [{ id: "tc", active: true }] },
    { id: "sp-audio", active: activeId === "sp-audio", folder: "/work/agent-audio", tabs: [{ id: "ta", active: true }] },
  ];
  const panes = [
    { pane: "pc", tab: "tc", terminal: "t1", cwd: "/work/agent-combat" },
    { pane: "pa", tab: "ta", terminal: "t2", cwd: "/work/agent-audio" },
  ];
  const terminals = [
    { id: "t1", agent: "claude", status: "working", turn: 2, cwd: "/work/agent-combat" },
    { id: "t2", agent: "codex", status: "done", turn: 5, cwd: "/work/agent-audio" },
  ];

  const env = loadPanelModule({
    spaces: makeSpaces("sp-combat"),
    panes,
    focused: { space: "sp-combat", pane: "pc", terminal: "t1", cwd: "/work/agent-combat" },
    terminals,
    fetchTree: async () => localTree,
  });
  const cx = makeTestCx();
  cx.trackSpawns = false;
  const panel = new env.Panel();
  panel.init(cx);
  cx.trackSpawns = true;

  panel.tick(cx, false);
  await cx.flush();
  assert.equal(env.treeFetches.length, 1);
  assert.equal(panel.activeWsId, "ws-combat");
  assert.equal(panel.activeAgent?.full, "t1");
  assert.equal(panel.activeAgent?.workspaceId, "ws-combat");

  const recentBefore = env.recentFetches.length;
  env.setSpaces(makeSpaces("sp-audio"));
  env.setFocused({ space: "sp-audio", pane: "pa", terminal: "t2", cwd: "/work/agent-audio" });
  panel.tick(cx, false);
  await cx.flush();

  assert.equal(env.treeFetches.length, 1, "same-host space switch must NEVER trigger fetchTree");
  assert.equal(panel.activeWsId, "ws-audio");
  assert.equal(panel.activeAgent?.full, "t2");
  assert.equal(panel.activeAgent?.workspaceId, "ws-audio");
  assert.ok(env.recentFetches.length > recentBefore, "switching activeAgent should refresh recent data for new agent");
  assert.equal(env.recentFetches.at(-1).opts.terminal, "t2");
  assert.equal(env.recentFetches.at(-1).opts.workspace, "ws-audio");
});

/* -------------------------------------------------------------------------- */
/* 15. GPUI diff.js Wide Diff Pane Recent Basis & Unopened File Tests         */
/* -------------------------------------------------------------------------- */

test("GPUI diff.js: selKey reacts to rel and diffBasis, d toggles basisOverride without mutating SELECTION, and unopened renders cleanly", async () => {
  const sharedState = new Map();
  const env = loadDiffModule({
    sharedState,
    spaces: [{ id: "sp-1", active: true, tabs: [{ id: "t1", active: true }] }],
    props: { view: "diff", space: "sp-1", on: null },
    fetchFileDiff: async () => ({
      lines: [],
      added: 0,
      deleted: 0,
      is_binary: false,
      note: null,
    }),
  });

  // 1) selKey changes on rel (unopened file with depot: null) and on diffBasis changes
  const baseSel = {
    on: null,
    workspaceId: "ws-1",
    depot: null,
    rel: "Notes/a.md",
    isOpened: false,
    diffBasis: { mode: "recent", turnId: 10, sinceMs: null, label: "Turn #2", relPath: "Notes/a.md" },
  };
  const k1 = env.selKey(baseSel);
  const kRelChanged = env.selKey({ ...baseSel, rel: "Notes/b.md" });
  const kBasisModeChanged = env.selKey({ ...baseSel, diffBasis: { ...baseSel.diffBasis, mode: "p4_have" } });
  const kBasisTurnChanged = env.selKey({ ...baseSel, diffBasis: { ...baseSel.diffBasis, turnId: 11 } });
  const kBasisMsChanged = env.selKey({ ...baseSel, diffBasis: { mode: "recent", turnId: null, sinceMs: 12345 } });

  assert.notEqual(k1, kRelChanged, "selKey must change when rel changes for unopened files");
  assert.notEqual(k1, kBasisModeChanged, "selKey must change when diffBasis.mode changes");
  assert.notEqual(k1, kBasisTurnChanged, "selKey must change when diffBasis.turnId changes");
  assert.notEqual(k1, kBasisMsChanged, "selKey must change when diffBasis.sinceMs changes");

  // 2) Wide diff pane `d` toggles basisOverride without writing to shared("perforce-sidecar.selection")
  const cx = makeTestCx();
  const pane = new env.DiffPane();
  pane.init(cx);

  const openedSel = {
    on: null,
    cwd: "/work/ws-1",
    workspaceId: "ws-1",
    workspaceName: "agent-combat",
    client: "dev_combat",
    cl: "501",
    clDesc: "Dash tuning",
    depot: "//depot/Game/Combat.cpp",
    rel: "Game/Combat.cpp",
    action: "edit",
    isOpened: true,
    diffBasis: { mode: "recent", turnId: 30, sinceMs: null, label: "Turn #3", relPath: "Game/Combat.cpp" },
  };
  sharedState.set("perforce-sidecar.selection", { byHost: { "": openedSel } });

  pane.render(cx);
  await cx.flush();
  assert.equal(env.diffLoads.length, 1);
  assert.deepEqual(env.diffLoads[0].basis, { sinceTurn: 30, sinceMs: null, relPath: "Game/Combat.cpp" });

  const selectionWritesBefore = env.sharedWrites.filter((w) => w.key === "perforce-sidecar.selection").length;

  // Press `d` -> switches to P4 Have via basisOverride, calls 5-arg fetchFileDiff (basis undefined), ZERO writes to SELECTION
  pane.key({ key: "d" }, cx);
  await cx.flush();
  assert.equal(pane.basisOverride, "p4_have");
  assert.equal(env.diffLoads.length, 2);
  assert.equal(env.diffLoads[1].depot, "//depot/Game/Combat.cpp");
  assert.equal(env.diffLoads[1].basis, undefined, "P4 Have basis for opened file must omit turn/window basis");
  assert.equal(
    env.sharedWrites.filter((w) => w.key === "perforce-sidecar.selection").length,
    selectionWritesBefore,
    "toggling diff basis in DiffPane must NEVER mutate shared('perforce-sidecar.selection')",
  );

  // Press `d` again -> returns to Turn #3 delta
  pane.key({ key: "d" }, cx);
  await cx.flush();
  assert.equal(pane.basisOverride, "recent");
  assert.equal(env.diffLoads.length, 3);
  assert.deepEqual(env.diffLoads[2].basis, { sinceTurn: 30, sinceMs: null, relPath: "Game/Combat.cpp" });
  assert.equal(
    env.sharedWrites.filter((w) => w.key === "perforce-sidecar.selection").length,
    selectionWritesBefore,
  );

  // 3) Unopened file (isOpened: false, depot: null) renders "Unopened (local)" cleanly and passes relPath on both bases
  const unopenedSel = {
    on: null,
    cwd: "/work/ws-1",
    workspaceId: "ws-1",
    workspaceName: "agent-combat",
    client: "dev_combat",
    cl: "",
    clDesc: "",
    depot: null,
    rel: "Notes/scratch.md",
    action: "add",
    fileType: "",
    isOpened: false,
    diffBasis: { mode: "recent", turnId: 30, sinceMs: null, label: "Turn #3", relPath: "Notes/scratch.md" },
  };
  sharedState.set("perforce-sidecar.selection", { byHost: { "": unopenedSel } });

  pane.render(cx);
  await cx.flush();
  assert.equal(pane.basisOverride, null, "new selection must reset basisOverride");
  assert.equal(env.diffLoads.at(-1).depot, null);
  assert.deepEqual(env.diffLoads.at(-1).basis, { sinceTurn: 30, sinceMs: null, relPath: "Notes/scratch.md" });

  // Render after load completes -> empty rows shows header + toolbar + state card with "Unopened (local)"
  const renderedTree = pane.render(cx);
  const renderedText = collectNodeText(renderedTree).join(" | ");
  assert.ok(
    renderedText.includes("Unopened (local)"),
    `expected rendered unopened wide diff pane to display "Unopened (local)", got: ${renderedText}`,
  );

  // Toggling `d` on unopened file still passes { relPath } with depot: null
  pane.key({ key: "d" }, cx);
  await cx.flush();
  assert.equal(pane.basisOverride, "p4_have");
  assert.equal(env.diffLoads.at(-1).depot, null);
  assert.deepEqual(env.diffLoads.at(-1).basis, { relPath: "Notes/scratch.md" });
  assert.equal(
    env.sharedWrites.filter((w) => w.key === "perforce-sidecar.selection").length,
    selectionWritesBefore,
  );
});

/* -------------------------------------------------------------------------- */
/* 16. Review-Fix R1 Regression Tests (Hidden/Remote Checkpoints, TTL, Labels)*/
/* -------------------------------------------------------------------------- */

test("GPUI panel.js: hidden-panel checkpointing fires with panel.tree === null and for remote terminals, skipping empty cwd & unmatched local", async () => {
  const sharedState = new Map();
  const env = loadPanelModule({
    sharedState,
    spaces: [{ id: "sp-local", active: true, folder: "/work/ws-local", tabs: [{ id: "t1", active: true }] }],
    layout: { id: "perforce-sidecar", hidden: true, type: "block", content: { mod: "perforce-sidecar" } },
    terminals: [
      { id: "t1", agent: "claude", status: "idle", turn: 1, cwd: "/work/ws-local" },
      { id: "t-nocwd", agent: "claude", status: "idle", turn: 1, cwd: "" },
    ],
  });
  const cx = makeTestCx();
  cx.trackSpawns = false;
  const panel = new env.Panel();
  panel.init(cx);
  cx.trackSpawns = true;

  // Panel has NEVER been opened: tree is null, loaded is false
  assert.equal(panel.tree, null);
  assert.equal(panel.loaded, false);
  assert.equal(panel.isShown(), false);

  // Initial snapshot while hidden
  panel.tick(cx, false);
  await cx.flush();
  assert.equal(env.checkpoints.length, 0);

  // Transition while panel.tree is still null: t1 fires, t-nocwd (empty cwd) is skipped
  env.setTerminals([
    { id: "t1", agent: "claude", status: "working", turn: 1, cwd: "/work/ws-local" },
    { id: "t-nocwd", agent: "claude", status: "working", turn: 1, cwd: "" },
  ]);
  panel.tick(cx, false);
  await cx.flush();
  assert.equal(env.checkpoints.length, 1, "hidden panel with panel.tree === null must still checkpoint valid cwd transitions");
  assert.deepEqual(env.checkpoints[0].target, { cwd: "/work/ws-local", on: null });
  assert.equal(env.checkpoints[0].opts.terminal, "t1");
  assert.equal(env.checkpoints[0].opts.event, "start");

  // Now simulate local panel loaded with local workspace tree only
  panel.loaded = true;
  panel.host = "";
  panel.tree = {
    workspaces: [{ workspace_id: "ws-local", name: "local", p4client: "dev_local", root_path: "/work/ws-local", changelists: [] }],
    active_overlaps: [],
    pending_approvals: [],
  };

  // Seed baseline snapshot for local-unmatched, local-matched, remote-vps, and empty-cwd terminals
  env.setTerminals([
    { id: "t-unmatched", agent: "claude", status: "idle", turn: 1, cwd: "/tmp/scratch" },
    { id: "t-matched", agent: "claude", status: "idle", turn: 1, cwd: "/work/ws-local/src" },
    { id: "vps/t9", on: "vps", agent: "codex", status: "idle", turn: 2, cwd: "/srv/vps-repo" },
    { id: "vps/t-empty", on: "vps", agent: "codex", status: "idle", turn: 1, cwd: null },
  ]);
  panel.pollTurnCheckpoints(cx);
  await cx.flush();

  // All 4 transition to working simultaneously
  env.setTerminals([
    { id: "t-unmatched", agent: "claude", status: "working", turn: 1, cwd: "/tmp/scratch" },
    { id: "t-matched", agent: "claude", status: "working", turn: 1, cwd: "/work/ws-local/src" },
    { id: "vps/t9", on: "vps", agent: "codex", status: "working", turn: 2, cwd: "/srv/vps-repo" },
    { id: "vps/t-empty", on: "vps", agent: "codex", status: "working", turn: 1, cwd: null },
  ]);
  panel.pollTurnCheckpoints(cx);
  await cx.flush();

  const sentAfterLoad = env.checkpoints.slice(1);
  assert.equal(sentAfterLoad.length, 2, "must fire for matched local and remote <machine>/tN, skipping unmatched local and empty cwd");
  assert.deepEqual(
    sentAfterLoad.map((c) => ({ on: c.target.on, cwd: c.target.cwd, terminal: c.opts.terminal })),
    [
      { on: null, cwd: "/work/ws-local/src", terminal: "t-matched" },
      { on: "vps", cwd: "/srv/vps-repo", terminal: "t9" },
    ],
  );
});

test("GPUI panel.js: LAST_CHECKPOINT TTL deduplicates within 10s, allows re-firing after >10s, and prunes expired entries", async () => {
  const sharedState = new Map();
  const env = loadPanelModule({
    sharedState,
    layout: { id: "perforce-sidecar", hidden: true, type: "block", content: { mod: "perforce-sidecar" } },
    terminals: [{ id: "t1", agent: "claude", status: "idle", turn: 1, cwd: "/work/ws-1" }],
  });
  const cx = makeTestCx();
  cx.trackSpawns = false;
  const panel = new env.Panel();
  panel.init(cx);
  cx.trackSpawns = true;

  // Initial observation
  panel.pollTurnCheckpoints(cx);
  await cx.flush();
  assert.equal(env.checkpoints.length, 0);

  // First transition fires checkpoint
  env.setTerminals([{ id: "t1", agent: "claude", status: "working", turn: 1, cwd: "/work/ws-1" }]);
  panel.pollTurnCheckpoints(cx);
  await cx.flush();
  assert.equal(env.checkpoints.length, 1);

  // Replaying same key within < 10_000ms is deduplicated
  panel.termSnapshotMap = new Map([["t1", { status: "idle", turn: 1, cwd: "/work/ws-1", agent: "claude" }]]);
  panel.pollTurnCheckpoints(cx);
  await cx.flush();
  assert.equal(env.checkpoints.length, 1, "same dedupKey within 10s TTL must be suppressed");

  // Expire "|t1|start|1" (> 10_000ms old) and plant both an expired stale entry and a still-fresh entry
  const now = Date.now();
  sharedState.set("perforce-sidecar.last-checkpoint", {
    "|t1|start|1": now - 10_500,
    "|old-host|t9|end|4": now - 25_000,
    "|fresh-host|t2|end|2": now - 2_000,
  });

  // Restarted terminal reusing t1 with turn 1 fires again once TTL expired
  panel.termSnapshotMap = new Map([["t1", { status: "idle", turn: 1, cwd: "/work/ws-1", agent: "claude" }]]);
  panel.pollTurnCheckpoints(cx);
  await cx.flush();
  assert.equal(env.checkpoints.length, 2, "same dedupKey after >10_000ms TTL must fire a new checkpoint");

  const updatedDedup = sharedState.get("perforce-sidecar.last-checkpoint");
  assert.ok(typeof updatedDedup["|t1|start|1"] === "number" && updatedDedup["|t1|start|1"] >= now);
  assert.equal(updatedDedup["|old-host|t9|end|4"], undefined, "expired entries must be pruned when writing LAST_CHECKPOINT");
  assert.ok(typeof updatedDedup["|fresh-host|t2|end|2"] === "number", "unexpired entries must be preserved");
});

test("GPUI panel.js & diff.js: unopened files label alternate basis 'Full File', opened files 'P4 Have', 0-stat preservation, checkpointError tooltip, and PS1 fail-open", async () => {
  const sharedState = new Map();
  const env = loadPanelModule({
    sharedState,
    spaces: [{ id: "sp-1", active: true, folder: "/work/ws-1", tabs: [{ id: "t1", active: true }] }],
    panes: [{ pane: "p1", tab: "t1", terminal: "t1", cwd: "/work/ws-1" }],
    focused: { space: "sp-1", pane: "p1", terminal: "t1", cwd: "/work/ws-1" },
    terminals: [{ id: "t1", agent: "claude", status: "done", turn: 3, cwd: "/work/ws-1" }],
    fetchFileDiff: async () => ({ lines: [], added: 0, deleted: 0, is_binary: false, note: null }),
  });
  const cx = makeTestCx();
  cx.trackSpawns = false;
  const panel = new env.Panel();
  panel.init(cx);
  cx.trackSpawns = true;

  panel.host = "";
  panel.space = "sp-1";
  panel.target = { cwd: "/work/ws-1", on: null };
  panel.loaded = true;
  panel.visible = true;
  panel.lastPoll = Date.now();
  panel.tree = {
    workspaces: [{
      workspace_id: "ws-1", name: "agent-combat", p4client: "dev_combat", role: "worker", root_path: "/work/ws-1", opened_total: 1,
      changelists: [{
        change: "501", kind: "work", description: "Dash", shelved: false,
        files: [{ depot_path: "//depot/Game/Combat.cpp", rel_path: "Game/Combat.cpp", action: "edit", added: 12, deleted: 5, overlaps: [] }],
      }],
    }],
    active_overlaps: [],
    pending_approvals: [],
  };
  panel.rebuild();
  panel.recentMode = "last-turn";
  panel.recentData = {
    turn: { id: 30, logical_turn: 3, status: "done", is_live: false, file_count: 2 },
    available_turns: [{ id: 30, logical_turn: 3, status: "done", is_live: false, file_count: 2 }],
    files: [
      {
        workspace_id: "ws-1", workspace_name: "agent-combat", p4client: "dev_combat",
        depot_path: "//depot/Game/Combat.cpp", rel_path: "Game/Combat.cpp",
        action: "edit", is_opened: true, added: 12, deleted: 5,
      },
      {
        workspace_id: "ws-1", workspace_name: "agent-combat", p4client: "dev_combat",
        depot_path: null, rel_path: "Notes/scratch.md",
        action: "add", is_opened: false, added: 10, deleted: 0,
      },
    ],
  };
  panel.rebuildRecent();
  panel.activeWsId = "ws-1";
  panel.activeAgent = { full: "t1", localId: "t1", on: null, agent: "claude", workspaceId: "ws-1", workspaceName: "agent-combat", status: "done", turn: 3, cwd: "/work/ws-1" };

  // 1) Checkpoint warning surfaces cleanly in agent chip tooltip
  panel.checkpointError = "px timed out";
  let panelTree = panel.render(cx);
  const chip = findNodeById(panelTree, "px-agent-chip");
  assert.ok(chip, "expected agent chip to render");
  assert.ok(
    String(chip._tooltip || "").includes("Checkpoint warning: px timed out"),
    `expected checkpointError in agent chip tooltip, got: ${chip._tooltip}`,
  );
  panel.checkpointError = null;

  // 2) Unopened file in panel.js labels alternate basis "Full File" (and tooltip mentions "Full File")
  panel.itemClick("rf:ws-1\0Notes/scratch.md", cx);
  await cx.flush();
  panel.key({ key: "d" }, cx); // toggle from recent delta -> alternate basis (p4_have)
  await cx.flush();

  panelTree = panel.render(cx);
  let basisPill = findNodeById(panelTree, "px-diff-basis-toggle");
  assert.ok(basisPill, "expected inline diff basis pill for unopened recent file");
  assert.equal(collectNodeText(basisPill).join(""), "Full File");
  assert.ok(
    String(basisPill._tooltip || "").includes("Full File"),
    `expected tooltip to mention Full File, got: ${basisPill._tooltip}`,
  );

  // Also verify 0-stat preservation once loaded: entry had added=10, loaded diff has added=0, deleted=0
  assert.equal(collectNodeText(panelTree).includes("+10"), false, "loaded 0-line diff must not fall back to stale entry added count");

  // While loading (before response completes), fallback to sel.f.added works
  panel.diff = { ...panel.diff, loading: true, meta: null, rows: [], added: 0, deleted: 0 };
  panelTree = panel.render(cx);
  assert.equal(collectNodeText(panelTree).includes("+10"), true, "loading diff should preserve entry added fallback");

  // 3) Opened file in panel.js still labels alternate basis "P4 Have"
  panel.itemClick("rf:ws-1\0Game/Combat.cpp", cx);
  await cx.flush();
  panel.key({ key: "d" }, cx);
  await cx.flush();

  panelTree = panel.render(cx);
  basisPill = findNodeById(panelTree, "px-diff-basis-toggle");
  assert.ok(basisPill);
  assert.equal(collectNodeText(basisPill).join(""), "P4 Have");
  assert.ok(String(basisPill._tooltip || "").includes("P4 Have"));

  // 4) diff.js wide diff toolbar labels alternate basis "Full File" for unopened and "P4 Have" for opened
  const diffShared = new Map();
  const diffEnv = loadDiffModule({
    sharedState: diffShared,
    spaces: [{ id: "sp-1", active: true, tabs: [{ id: "t1", active: true }] }],
    props: { view: "diff", space: "sp-1", on: null },
  });
  const pane = new diffEnv.DiffPane();
  pane.init(cx);

  diffShared.set("perforce-sidecar.selection", {
    byHost: {
      "": {
        on: null, cwd: "/work/ws-1", workspaceId: "ws-1", workspaceName: "agent-combat",
        client: "dev_combat", cl: "", depot: null, rel: "Notes/scratch.md", action: "add",
        isOpened: false,
        diffBasis: { mode: "recent", turnId: 30, sinceMs: null, label: "Turn #3", relPath: "Notes/scratch.md" },
      },
    },
  });
  let diffTree = pane.render(cx);
  await cx.flush();
  diffTree = pane.render(cx);
  let haveBtn = findNodeById(diffTree, "pxd-basis-have");
  assert.ok(haveBtn, "expected wide diff alternate basis button");
  assert.equal(collectNodeText(haveBtn).join(""), "Full File");
  assert.ok(String(haveBtn._tooltip || "").includes("full file"));

  diffShared.set("perforce-sidecar.selection", {
    byHost: {
      "": {
        on: null, cwd: "/work/ws-1", workspaceId: "ws-1", workspaceName: "agent-combat",
        client: "dev_combat", cl: "501", depot: "//depot/Game/Combat.cpp", rel: "Game/Combat.cpp", action: "edit",
        isOpened: true,
        diffBasis: { mode: "recent", turnId: 30, sinceMs: null, label: "Turn #3", relPath: "Game/Combat.cpp" },
      },
    },
  });
  diffTree = pane.render(cx);
  await cx.flush();
  diffTree = pane.render(cx);
  haveBtn = findNodeById(diffTree, "pxd-basis-have");
  assert.ok(haveBtn);
  assert.equal(collectNodeText(haveBtn).join(""), "P4 Have");
  assert.ok(String(haveBtn._tooltip || "").includes("P4 have"));

  // 5) PowerShell hook removes [ValidateSet(...)] so invalid phase exits 0 fail-open
  const ps1Src = fs.readFileSync(path.resolve(__dirname, "../shims/hooks/recent-edit-hook.ps1"), "utf8");
  assert.equal(ps1Src.includes("[ValidateSet("), false, "recent-edit-hook.ps1 must not use [ValidateSet(...)] which fails closed");
  assert.match(ps1Src, /-notin\s+@\(\s*"pre",\s*"post",\s*"stop"\s*\)/, "recent-edit-hook.ps1 must fail-open on unknown phase");
});

/* -------------------------------------------------------------------------- */
/* 17. Wave 3B: Pure recent.js Unit Tests (Timeline, Provenance, Sort, Review)*/
/* -------------------------------------------------------------------------- */

test("recent.js: describeTurnPosition handles latest, historical k/N, single turn, empty/unmatched, and status labels", () => {
  const turns = [
    { id: 30, logical_turn: 3, status: "working", is_live: true },
    { id: 20, logical_turn: 2, status: "blocked", is_live: false },
    { id: 10, logical_turn: 1, status: "done", is_live: false },
  ];

  // Latest in multi-turn list (index 0 -> 1/3, isLatest: true, working -> Live)
  assert.deepEqual(Recent.describeTurnPosition(turns[0], turns), {
    index: 0,
    total: 3,
    positionLabel: "1/3",
    isLatest: true,
    isHistorical: false,
    statusLabel: "Live",
    isLive: true,
  });

  // Historical index 1 -> 2/3, blocked -> Blocked (isLive: true)
  assert.deepEqual(Recent.describeTurnPosition(turns[1], turns), {
    index: 1,
    total: 3,
    positionLabel: "2/3",
    isLatest: false,
    isHistorical: true,
    statusLabel: "Blocked",
    isLive: true,
  });

  // Oldest historical index 2 -> 3/3, done -> Done (isLive: false)
  assert.deepEqual(Recent.describeTurnPosition(turns[2], turns), {
    index: 2,
    total: 3,
    positionLabel: "3/3",
    isLatest: false,
    isHistorical: true,
    statusLabel: "Done",
    isLive: false,
  });

  // Match by logical_turn when id is omitted
  const byLogical = Recent.describeTurnPosition({ logical_turn: 2 }, turns);
  assert.equal(byLogical.index, 1);
  assert.equal(byLogical.positionLabel, "2/3");
  assert.equal(byLogical.statusLabel, "Blocked");

  // Single turn -> "Latest"
  assert.deepEqual(Recent.describeTurnPosition(turns[2], [turns[2]]), {
    index: 0,
    total: 1,
    positionLabel: "Latest",
    isLatest: true,
    isHistorical: false,
    statusLabel: "Done",
    isLive: false,
  });

  // Empty/unmatched fallback
  assert.deepEqual(Recent.describeTurnPosition({ id: 99, status: "done" }, []), {
    index: -1,
    total: 0,
    positionLabel: "Latest",
    isLatest: true,
    isHistorical: false,
    statusLabel: "Done",
    isLive: false,
  });
  assert.deepEqual(Recent.describeTurnPosition(null, turns), {
    index: -1,
    total: 3,
    positionLabel: "",
    isLatest: true,
    isHistorical: false,
    statusLabel: "Done",
    isLive: false,
  });
});

test("recent.js: formatTurnPickerItem formats Live, Blocked, Done, 0f, missing timestamps, and Current/Latest badges", () => {
  const now = 1_700_000_000_000;

  const live = Recent.formatTurnPickerItem(
    {
      id: 30,
      logical_turn: 3,
      status: "working",
      file_count: 4,
      started_at_ms: now - 15_000,
      agent_name: "claude",
      terminal_id: "t1",
    },
    { isCurrent: true, isLatest: true, nowMs: now },
  );
  assert.deepEqual(live, {
    label: "Turn #3 · Live · 4f (Current)",
    sublabel: "claude (t1) · started 15s ago",
    badge: "Current · Latest",
    statusKind: "live",
  });

  const blocked = Recent.formatTurnPickerItem(
    {
      id: 25,
      logical_turn: 2,
      status: "blocked",
      file_count: 0,
      started_at_ms: null,
      agent_name: "codex",
    },
    { isCurrent: false, isLatest: true, nowMs: now },
  );
  assert.deepEqual(blocked, {
    label: "Turn #2 · Blocked · 0f (Latest)",
    sublabel: "codex",
    badge: "Latest",
    statusKind: "blocked",
  });

  const done = Recent.formatTurnPickerItem(
    {
      id: 10,
      logical_turn: 1,
      status: "done",
      end_state: "aborted",
      file_count: 2,
      ended_at_ms: now - 180_000,
      agent_name: "claude",
      terminal_id: "t1",
    },
    { isCurrent: true, isLatest: false, nowMs: now },
  );
  assert.deepEqual(done, {
    label: "Turn #1 · 3m ago · 2f (Current)",
    sublabel: "claude (t1) · aborted",
    badge: "Current",
    statusKind: "done",
  });

  // Missing timestamp + 0f + neither current nor latest
  const minimal = Recent.formatTurnPickerItem(
    { id: 5, logical_turn: 5, status: "done", file_count: 0 },
    { isCurrent: false, isLatest: false, nowMs: now },
  );
  assert.deepEqual(minimal, {
    label: "Turn #5 · 0f",
    sublabel: "",
    badge: "",
    statusKind: "done",
  });

  // Null input degrades cleanly
  assert.deepEqual(Recent.formatTurnPickerItem(null), {
    label: "Turn",
    sublabel: "",
    badge: "",
    statusKind: "done",
  });
});

test("recent.js: parseBasisSource and formatBasisProvenance cover all canonical Rust sources, unknown fallback, historical frozen, and non-recent modes", () => {
  assert.equal(Recent.parseBasisSource("Turn #3 (turn_start)"), "turn_start");
  assert.equal(Recent.parseBasisSource("Turn #3 (p4_have)"), "p4_have");
  assert.equal(Recent.parseBasisSource("Since 14:22:00 UTC (prior_rev)"), "prior_rev");
  assert.equal(Recent.parseBasisSource("hook_pre"), "hook_pre");
  assert.equal(Recent.parseBasisSource("", "new_file"), "new_file");
  assert.equal(Recent.parseBasisSource(null, null), null);

  const sourceCases = [
    ["turn_start", "Turn snapshot", "ok", false],
    ["prior_rev", "Prior snapshot", "ok", false],
    ["hook_pre", "Pre-edit hook", "ok", false],
    ["new_file", "New file", "ok", false],
    ["p4_have", "P4 have fallback", "warn", true],
  ];

  for (const [src, shortLabel, tone, isFallback] of sourceCases) {
    const prov = Recent.formatBasisProvenance({
      meta: { basis_label: `Turn #3 (${src})` },
      selBasis: { label: "Turn #3", isHistorical: false },
      isOpened: true,
      showingRecent: true,
    });
    assert.equal(prov.source, src, `source for ${src}`);
    assert.equal(prov.shortLabel, shortLabel, `shortLabel for ${src}`);
    assert.equal(prov.tone, tone, `tone for ${src}`);
    assert.equal(prov.isFallback, isFallback, `isFallback for ${src}`);
    assert.equal(prov.isHistorical, false);
    if (isFallback) {
      assert.equal(prov.comparisonText, "P4 have → Working copy (fallback)");
      assert.match(prov.detail, /fell back to P4 have/i);
    } else {
      assert.equal(prov.comparisonText, "Turn #3 → Working copy");
    }
  }

  // Rolling-window Rust basis_label format ("Since 14:22:00 UTC (prior_rev)")
  const windowProv = Recent.formatBasisProvenance({
    meta: { basis_label: "Since 14:22:00 UTC (prior_rev)" },
    selBasis: { label: "Last 15m", isHistorical: false, baselineSource: "prior_rev" },
    isOpened: true,
    showingRecent: true,
  });
  assert.equal(windowProv.source, "prior_rev");
  assert.equal(windowProv.shortLabel, "Prior snapshot");
  assert.equal(windowProv.tone, "ok");
  assert.equal(windowProv.isFallback, false);
  assert.equal(windowProv.comparisonText, "Last 15m → Working copy");

  // Graceful unknown-source fallback (tone: "muted", no crash)
  const unknownWithLabel = Recent.formatBasisProvenance({
    meta: { basis_label: "Turn #3 (future_source)" },
    selBasis: { label: "Turn #3", isHistorical: false },
    isOpened: true,
    showingRecent: true,
  });
  assert.equal(unknownWithLabel.source, "future_source");
  assert.equal(unknownWithLabel.shortLabel, "Turn #3");
  assert.equal(unknownWithLabel.tone, "muted");
  assert.equal(unknownWithLabel.isFallback, false);

  const unknownNoLabel = Recent.formatBasisProvenance({
    meta: { basis_label: "custom_unmapped" },
    selBasis: null,
    isOpened: true,
    showingRecent: true,
  });
  assert.equal(unknownNoLabel.source, "custom_unmapped");
  assert.equal(unknownNoLabel.shortLabel, "Recent delta");
  assert.equal(unknownNoLabel.tone, "muted");
  assert.equal(unknownNoLabel.isFallback, false);

  // Historical frozen-at-turn-end (exact & fallback)
  const histExact = Recent.formatBasisProvenance({
    meta: { basis_label: "Turn #2 (turn_start)" },
    selBasis: { label: "Turn #2", isHistorical: true },
    isOpened: true,
    showingRecent: true,
  });
  assert.equal(histExact.isHistorical, true);
  assert.equal(histExact.comparisonText, "Turn #2 start → end (frozen)");
  assert.equal(histExact.tone, "ok");

  const histFallback = Recent.formatBasisProvenance({
    meta: null,
    selBasis: { label: "Turn #2", isHistorical: true, baselineSource: "p4_have" },
    isOpened: true,
    showingRecent: true,
  });
  assert.equal(histFallback.isHistorical, true);
  assert.equal(histFallback.isFallback, true);
  assert.equal(histFallback.tone, "warn");
  assert.equal(histFallback.comparisonText, "P4 have → Turn #2 end (fallback)");

  // Non-recent modes: opened P4 Have (with and without have_rev) + unopened Full File
  const p4WithRev = Recent.formatBasisProvenance({
    meta: { have_rev: 7 },
    selBasis: { label: "Turn #3" },
    isOpened: true,
    showingRecent: false,
  });
  assert.equal(p4WithRev.shortLabel, "P4 Have");
  assert.equal(p4WithRev.comparisonText, "P4 have #7 → Working copy");
  assert.equal(p4WithRev.isFallback, false);

  const p4NoRev = Recent.formatBasisProvenance({
    meta: null,
    selBasis: null,
    isOpened: true,
    showingRecent: false,
  });
  assert.equal(p4NoRev.shortLabel, "P4 Have");
  assert.equal(p4NoRev.comparisonText, "P4 have → Working copy");

  const fullFile = Recent.formatBasisProvenance({
    meta: null,
    selBasis: { label: "Turn #3" },
    isOpened: false,
    showingRecent: false,
  });
  assert.equal(fullFile.shortLabel, "Full File");
  assert.equal(fullFile.comparisonText, "Full local file (unopened)");
  assert.equal(fullFile.isFallback, false);
});

test("recent.js: sortRecentFiles supports recent, path, and delta modes without mutating input", () => {
  const entries = [
    {
      id: "clean-new",
      ws: { name: "ws-alpha" },
      cl: { change: "401" },
      f: { rel_path: "src/b.cpp", is_opened: true, added: 5, deleted: 5, modified_at_ms: 5000 },
    },
    {
      id: "unopened-big",
      ws: { name: "ws-alpha" },
      cl: { change: "" },
      f: { rel_path: "notes/a.md", is_opened: false, added: 80, deleted: 20, modified_at_ms: 4000 },
    },
    {
      id: "overlap-old",
      ws: { name: "ws-beta" },
      cl: { change: "300" },
      f: { rel_path: "src/z.cpp", is_opened: true, overlaps: ["dev2"], added: 1, deleted: 0, modified_at_ms: 1000 },
    },
    {
      id: "unresolved",
      ws: { name: "ws-alpha" },
      cl: { change: "502" },
      f: { rel_path: "src/c.cpp", is_opened: true, unresolved: true, added: 15, deleted: 15, modified_at_ms: 2000 },
    },
    {
      id: "other-lock",
      ws: { name: "ws-alpha" },
      cl: { change: "default" },
      f: { rel_path: "src/d.cpp", is_opened: true, other_lock: true, added: 2, deleted: 2, modified_at_ms: 6000 },
    },
    {
      id: "outdated",
      ws: { name: "ws-alpha" },
      cl: { change: "502" },
      f: { rel_path: "src/a.cpp", is_opened: true, have_rev: 1, head_rev: 3, added: 30, deleted: 0, modified_at_ms: 3000 },
    },
  ];
  const origIds = entries.map((e) => e.id);

  // "recent": risk score DESC (overlap 4 > unresolved 3 > other_lock 2 > outdated 1 > clean 0) -> mtime DESC -> path ASC
  const byRecent = Recent.sortRecentFiles(entries, "recent");
  assert.deepEqual(
    byRecent.map((e) => e.id),
    ["overlap-old", "unresolved", "other-lock", "outdated", "clean-new", "unopened-big"],
  );

  // "path": ws ASC -> opened before unopened -> numeric CL DESC (502 > 401) -> default -> unopened -> rel_path ASC
  const byPath = Recent.sortRecentFiles(entries, "path");
  assert.deepEqual(
    byPath.map((e) => e.id),
    ["outdated", "unresolved", "clean-new", "other-lock", "unopened-big", "overlap-old"],
  );

  // "delta": (added + deleted) DESC (100 > 30 [mtime 3000] > 30 [mtime 2000] > 10 > 4 > 1)
  const byDelta = Recent.sortRecentFiles(entries, "delta");
  assert.deepEqual(
    byDelta.map((e) => e.id),
    ["unopened-big", "outdated", "unresolved", "clean-new", "other-lock", "overlap-old"],
  );

  // Non-mutating invariant
  assert.deepEqual(entries.map((e) => e.id), origIds, "sortRecentFiles must never mutate the input array");
});

test("recent.js: makeReviewKey isolates turn-scoped and rolling-window-scoped keys cleanly", () => {
  const t30 = Recent.makeReviewKey({ turnId: 30, mode: "last-turn", wsId: "ws-1", relPath: "src/a.cpp" });
  const t20 = Recent.makeReviewKey({ turnId: 20, mode: "last-turn", wsId: "ws-1", relPath: "src/a.cpp" });
  const t0 = Recent.makeReviewKey({ turnId: 0, mode: "last-turn", wsId: "ws-1", relPath: "src/a.cpp" });
  const w15 = Recent.makeReviewKey({ turnId: null, mode: "15m", wsId: "ws-1", relPath: "src/a.cpp" });
  const w1h = Recent.makeReviewKey({ turnId: null, mode: "1h", wsId: "ws-1", relPath: "src/a.cpp" });

  assert.equal(t30, "turn:30\0ws-1\0src/a.cpp");
  assert.equal(t20, "turn:20\0ws-1\0src/a.cpp");
  assert.equal(t0, "turn:0\0ws-1\0src/a.cpp");
  assert.equal(w15, "mode:15m\0ws-1\0src/a.cpp");
  assert.equal(w1h, "mode:1h\0ws-1\0src/a.cpp");
  assert.equal(new Set([t30, t20, t0, w15, w1h]).size, 5);
});

/* -------------------------------------------------------------------------- */
/* 18. Wave 3B: Panel UI/UX End-to-End Behavioral & Regression Tests          */
/* -------------------------------------------------------------------------- */

function makePanelFixture(opts = {}) {
  const now = Date.now();
  const turns = opts.turns ?? [
    { id: 30, logical_turn: 3, status: "done", is_live: false, file_count: 2, ended_at_ms: now - 30_000, agent_name: "claude", terminal_id: "t1" },
    { id: 20, logical_turn: 2, status: "done", is_live: false, file_count: 1, ended_at_ms: now - 120_000, agent_name: "claude", terminal_id: "t1" },
    { id: 10, logical_turn: 1, status: "done", is_live: false, file_count: 1, ended_at_ms: now - 300_000, agent_name: "claude", terminal_id: "t1" },
  ];
  const recentByTurn = opts.recentByTurn ?? {
    30: {
      turn: turns[0],
      available_turns: turns,
      files: [
        {
          workspace_id: "ws-1", workspace_name: "agent-combat", p4client: "dev_combat",
          depot_path: "//depot/Game/Combat.cpp", rel_path: "Game/Combat.cpp",
          action: "edit", is_opened: true, added: 6, deleted: 2,
          modified_at_ms: now - 35_000, baseline_source: "turn_start",
        },
        {
          workspace_id: "ws-1", workspace_name: "agent-combat", p4client: "dev_combat",
          depot_path: null, rel_path: "Notes/scratch.md",
          action: "add", is_opened: false, added: 20, deleted: 0,
          modified_at_ms: now - 25_000, baseline_source: "new_file",
        },
      ],
    },
    20: {
      turn: turns[1],
      available_turns: turns,
      files: [
        {
          workspace_id: "ws-1", workspace_name: "agent-combat", p4client: "dev_combat",
          depot_path: "//depot/Game/Combat.cpp", rel_path: "Game/Combat.cpp",
          action: "edit", is_opened: true, added: 3, deleted: 1,
          modified_at_ms: now - 125_000, baseline_source: "turn_start",
        },
      ],
    },
    10: {
      turn: turns[2],
      available_turns: turns,
      files: [
        {
          workspace_id: "ws-1", workspace_name: "agent-combat", p4client: "dev_combat",
          depot_path: "//depot/Game/Audio.cpp", rel_path: "Game/Audio.cpp",
          action: "edit", is_opened: true, added: 9, deleted: 0,
          modified_at_ms: now - 305_000, baseline_source: "p4_have",
        },
      ],
    },
  };

  const tree = opts.tree ?? {
    workspaces: [
      {
        workspace_id: "ws-1", name: "agent-combat", p4client: "dev_combat", role: "worker",
        root_path: "/work/ws-1", opened_total: 2,
        changelists: [
          {
            change: "501", kind: "work", description: "Combat tuning", shelved: false,
            files: [
              {
                depot_path: "//depot/Game/Combat.cpp", rel_path: "Game/Combat.cpp",
                action: "edit", file_type: "text", have_rev: 2, head_rev: 4,
                other_lock: true, unresolved: true, overlaps: ["dev_audio"],
                added: 6, deleted: 2,
              },
            ],
          },
          {
            change: "default", kind: "work", description: "", shelved: false,
            files: [
              {
                depot_path: "//depot/Game/Audio.cpp", rel_path: "Game/Audio.cpp",
                action: "edit", file_type: "text", have_rev: 1, head_rev: 1,
                overlaps: [], added: 9, deleted: 0,
              },
            ],
          },
        ],
      },
    ],
    active_overlaps: [],
    pending_approvals: [],
  };

  const sharedState = opts.sharedState ?? new Map();
  const hostOn = opts.hostOn ?? null;
  const host = hostOn ?? "";
  const spaceId = opts.spaceId ?? "sp-1";
  const env = loadPanelModule({
    sharedState,
    storage: opts.storage,
    spaces: opts.spaces ?? [{ id: spaceId, active: true, machine: hostOn, folder: "/work/ws-1", tabs: [{ id: "t1", active: true }] }],
    panes: opts.panes ?? [{ pane: "p1", tab: "t1", terminal: hostOn ? `${hostOn}/t1` : "t1", cwd: "/work/ws-1" }],
    focused: opts.focused ?? { space: spaceId, pane: "p1", terminal: hostOn ? `${hostOn}/t1` : "t1", cwd: "/work/ws-1" },
    terminals: opts.terminals ?? [{ id: hostOn ? `${hostOn}/t1` : "t1", on: hostOn, agent: "claude", status: "done", turn: 3, cwd: "/work/ws-1" }],
    fetchRecent: opts.fetchRecent ?? (async (_target, rOpts) => recentByTurn[rOpts?.turnId ?? 30]),
    fetchFileDiff: opts.fetchFileDiff ?? (async (_target, _wsId, _depot, _limit, _shelved, basis) => ({
      lines: ["@@ -1,1 +1,2 @@", "+change"],
      added: 1,
      deleted: 0,
      is_binary: false,
      basis_label: basis?.sinceTurn
        ? `Turn #${basis.sinceTurn === 20 ? 2 : basis.sinceTurn === 10 ? 1 : 3} (turn_start)`
        : (basis?.sinceMs != null ? "Since 14:22:00 UTC (prior_rev)" : undefined),
      have_rev: 2,
    })),
    fetchTree: async () => tree,
  });

  const cx = makeTestCx();
  cx.clipboard = [];
  cx.write_to_clipboard = (txt) => { cx.clipboard.push(txt); };
  cx.trackSpawns = false;
  const panel = new env.Panel();
  panel.init(cx);
  cx.trackSpawns = true;

  panel.host = host;
  panel.space = spaceId;
  panel.target = { cwd: "/work/ws-1", on: hostOn };
  panel.loaded = true;
  panel.visible = true;
  panel.lastPoll = Date.now();
  panel.lastRecentPoll = Date.now();
  panel.tree = tree;
  panel.rebuild();
  panel.activeWsId = "ws-1";
  panel.activeAgent = {
    full: hostOn ? `${hostOn}/t1` : "t1",
    localId: "t1",
    on: hostOn,
    agent: "claude",
    workspaceId: "ws-1",
    workspaceName: "agent-combat",
    status: "done",
    turn: 3,
    cwd: "/work/ws-1",
  };
  panel.recentData = recentByTurn[30];
  panel.rebuildRecent();

  return { env, panel, cx, turns, recentByTurn };
}

test("GPUI panel.js: historical turn picker overlay, position 2/3, Historical/Latest anchors, 0 shortcut, and stale-turn All CLs refresh", async () => {
  const { env, panel, cx } = makePanelFixture();
  panel.setRecentMode("last-turn", cx);
  await cx.flush();

  // At latest turn (Turn #3): no Historical/Latest badges
  let tree = panel.render(cx);
  assert.equal(findNodeById(tree, "px-turn-historical"), null);
  assert.equal(findNodeById(tree, "px-turn-latest"), null);

  // Step to older turn (Turn #2, id 20)
  panel.key({ key: "," }, cx);
  await cx.flush();
  assert.equal(panel.recentTurnId, 20);

  tree = panel.render(cx);
  const histBadge = findNodeById(tree, "px-turn-historical");
  const latestBtn = findNodeById(tree, "px-turn-latest");
  const trigger = findNodeById(tree, "px-turn-picker-trigger");
  assert.ok(histBadge, "expected px-turn-historical badge on historical turn");
  assert.ok(latestBtn, "expected px-turn-latest button on historical turn");
  assert.ok(trigger, "expected px-turn-picker-trigger");
  assert.match(collectNodeText(trigger).join(" "), /Turn #2 · 2\/3/, "turn label must show position 2/3");

  // Click turn picker trigger in Turns mode -> toggles inline collapsible Turn Timeline (no transient popup!)
  trigger._onClick({}, cx);
  assert.equal(panel.turnListOpen, true, "clicking px-turn-picker-trigger in Turns mode must open inline turn timeline");
  assert.equal(env.overlays.length, 0, "inline turn timeline must not open a modal popup");
  tree = panel.render(cx);
  const timeline = findNodeById(tree, "px-turn-timeline");
  assert.ok(timeline, "expected inline #px-turn-timeline drawer");
  const turnVlist = findAllNodes(timeline, (n) => n._tag === "v_virtual_list" && n._id === "px-turn-list")[0];
  assert.ok(turnVlist, "expected virtualized px-turn-list inside inline timeline");
  turnVlist._onItemClick("turn:10", cx);
  await cx.flush();
  assert.equal(panel.recentTurnId, 10);
  assert.equal(panel.turnListOpen, true, "clicking a turn in inline timeline keeps timeline open for rapid browsing");
  tree = panel.render(cx);
  assert.match(collectNodeText(findNodeById(tree, "px-turn-picker-trigger")).join(" "), /Turn #1 · 3\/3/);

  // Direct openTurnPicker() overlay also works cleanly and dispatches select-turn
  panel.openTurnPicker();
  assert.equal(env.overlays.length, 1);
  const pickerMenu = env.overlays[0].props.menu;
  assert.ok(pickerMenu.some((item) => item.label === "Jump to Latest" && item.shortcut === "0"));
  const turn2ItemIdx = pickerMenu.findIndex((item) => String(item.label || "").includes("Turn #2"));
  assert.ok(turn2ItemIdx >= 0, "expected Turn #2 entry in turn picker overlay");
  env.setProps({ menu: pickerMenu, overlay: "ov-turn-picker" });
  const overlayTree = env.copyMenu();
  const turn2Row = findNodeById(overlayTree, `px-menu-${turn2ItemIdx}`);
  assert.ok(turn2Row && typeof turn2Row._onClick === "function");
  turn2Row._onClick({}, cx);
  assert.equal(env.closeOverlays, 1);
  assert.equal(env.sharedState.get("perforce-sidecar.panel-action").action, "select-turn");
  assert.equal(env.sharedState.get("perforce-sidecar.panel-action").turnId, 20);
  panel.pollSharedRequests(cx);
  await cx.flush();
  assert.equal(panel.recentTurnId, 20);
  panel.turnListOpen = false;

  // Press `0` -> returns to latest turn
  panel.key({ key: "0" }, cx);
  await cx.flush();
  assert.equal(panel.recentTurnId, null);
  tree = panel.render(cx);
  assert.equal(findNodeById(tree, "px-turn-historical"), null);
  assert.equal(findNodeById(tree, "px-turn-latest"), null);

  // Step older again and click px-turn-latest -> returns to latest
  panel.key({ key: "," }, cx);
  await cx.flush();
  assert.equal(panel.recentTurnId, 20);
  tree = panel.render(cx);
  findNodeById(tree, "px-turn-latest")._onClick({}, cx);
  await cx.flush();
  assert.equal(panel.recentTurnId, null);

  // Step older again, then switch to All CLs -> clears recentTurnId AND immediately refreshes latest turn so All CLs never shows stale badges
  panel.key({ key: "," }, cx);
  await cx.flush();
  assert.equal(panel.recentTurnId, 20);
  const fetchesBeforeAll = env.recentFetches.length;

  panel.setRecentMode("all", cx);
  await cx.flush();
  assert.equal(panel.recentMode, "all");
  assert.equal(panel.recentTurnId, null, "switching to All CLs must clear recentTurnId");
  assert.equal(
    env.recentFetches.length,
    fetchesBeforeAll + 1,
    "switching from a historical turn to All CLs must immediately trigger refreshRecent",
  );
  assert.equal(env.recentFetches.at(-1).opts.window, "last-turn");
  assert.equal(env.recentFetches.at(-1).opts.turnId, null);
});

test("GPUI panel.js: diff basis provenance sub-bar (exact, p4_have fallback, historical) and guided empty-state recovery CTA", async () => {
  let nextDiffResponse = {
    lines: ["@@ -1,1 +1,2 @@", "+hi"],
    added: 1,
    deleted: 0,
    is_binary: false,
    basis_label: "Turn #3 (turn_start)",
    have_rev: 2,
  };
  const { env, panel, cx } = makePanelFixture({
    fetchFileDiff: async () => nextDiffResponse,
  });

  panel.setRecentMode("last-turn", cx);
  await cx.flush();

  // 1) Exact snapshot provenance & spatially fixed [Δ Turn #3 | P4 Have] segments
  let tree = panel.render(cx);
  const basisBar = findNodeById(tree, "px-diff-basis-bar");
  assert.ok(basisBar);
  assert.equal(collectNodeText(findNodeById(tree, "px-diff-basis-toggle")).join(""), "Δ Turn #3");
  assert.equal(collectNodeText(findNodeById(tree, "px-diff-basis-alt")).join(""), "P4 Have");
  let provNode = findNodeById(tree, "px-diff-provenance");
  assert.equal(collectNodeText(provNode).join(""), "Turn snapshot");
  assert.equal(collectNodeSvgs(provNode).includes("mods/perforce-sidecar/alert.svg"), false);

  // Toggling to P4 Have keeps Δ Turn #3 on the left and P4 Have on the right (no position swap)
  panel.setDiffBasis("p4_have", cx);
  await cx.flush();
  tree = panel.render(cx);
  const segChildren = findNodeById(tree, "px-diff-basis-bar")._children[0]._children;
  assert.equal(collectNodeText(segChildren[0]).join(""), "Δ Turn #3", "left segment must stay Δ Turn #3");
  assert.equal(collectNodeText(segChildren[1]).join(""), "P4 Have", "right segment must stay P4 Have");
  assert.equal(collectNodeText(findNodeById(tree, "px-diff-basis-toggle")).join(""), "P4 Have");
  assert.match(collectNodeText(findNodeById(tree, "px-diff-provenance")).join(""), /P4 have #2/);
  panel.setDiffBasis("recent", cx);
  await cx.flush();

  // 2) Amber p4_have fallback provenance
  nextDiffResponse = {
    lines: ["@@ -1,1 +1,2 @@", "+hi"],
    added: 1,
    deleted: 0,
    is_binary: false,
    basis_label: "Turn #3 (p4_have)",
    have_rev: 2,
  };
  panel.loadDiff(cx);
  await cx.flush();
  tree = panel.render(cx);
  provNode = findNodeById(tree, "px-diff-provenance");
  assert.equal(collectNodeText(provNode).join(""), "P4 have fallback");
  assert.ok(
    collectNodeSvgs(provNode).includes("mods/perforce-sidecar/alert.svg"),
    "p4_have fallback provenance must render visible alert SVG",
  );

  // 3) Historical frozen turn provenance
  nextDiffResponse = {
    lines: ["@@ -1,1 +1,2 @@", "+hist"],
    added: 1,
    deleted: 0,
    is_binary: false,
    basis_label: "Turn #2 (turn_start)",
    have_rev: 2,
  };
  panel.key({ key: "," }, cx);
  await cx.flush();
  tree = panel.render(cx);
  provNode = findNodeById(tree, "px-diff-provenance");
  assert.equal(collectNodeText(provNode).join(""), "Turn snapshot");
  assert.ok(
    collectNodeSvgs(provNode).includes("mods/perforce-sidecar/clock.svg"),
    "historical turn provenance must render clock SVG",
  );
  assert.match(String(provNode._tooltip || ""), /frozen/i);

  // 4) Guided empty-state recovery CTA (opened file -> Compare against P4 Have; unopened -> Show Full File)
  panel.key({ key: "0" }, cx);
  await cx.flush();
  nextDiffResponse = {
    lines: [],
    added: 0,
    deleted: 0,
    is_binary: false,
    note: null,
    basis_label: "Turn #3 (turn_start)",
    have_rev: 2,
  };
  panel.loadDiff(cx);
  await cx.flush();

  tree = panel.render(cx);
  assert.ok(collectNodeText(tree).join(" ").includes("No content changes in Turn #3"));
  const switchBtn = findNodeById(tree, "px-diff-empty-switch-basis");
  assert.ok(switchBtn, "expected px-diff-empty-switch-basis CTA");
  assert.equal(collectNodeText(switchBtn).join(""), "Compare against P4 Have");

  const loadsBefore = env.diffLoads.length;
  switchBtn._onClick({}, cx);
  await cx.flush();
  assert.equal(panel.diffBasisMode, "p4_have");
  assert.equal(env.diffLoads.length, loadsBefore + 1);
  assert.equal(env.diffLoads.at(-1).basis, undefined, "switching opened file to P4 Have omits turn basis");

  // Unopened file empty-state CTA shows "Show Full File"
  panel.itemClick("rf:ws-1\0Notes/scratch.md", cx);
  await cx.flush();
  tree = panel.render(cx);
  const unopenedSwitchBtn = findNodeById(tree, "px-diff-empty-switch-basis");
  assert.ok(unopenedSwitchBtn);
  assert.equal(collectNodeText(unopenedSwitchBtn).join(""), "Show Full File");
  unopenedSwitchBtn._onClick({}, cx);
  await cx.flush();
  assert.equal(panel.diffBasisMode, "p4_have");
  assert.deepEqual(env.diffLoads.at(-1).basis, { relPath: "Notes/scratch.md" });
});

test("GPUI panel.js: P4 risk/CL continuity in recentFileRow, WCAG non-color fileRow badge, and Reveal in All CLs", async () => {
  const now = Date.now();
  const multiWsTree = {
    workspaces: [
      {
        workspace_id: "ws-1", name: "agent-combat", p4client: "dev_combat", role: "worker",
        root_path: "/work/ws-1", opened_total: 2,
        changelists: [
          {
            change: "501", kind: "work", description: "Combat tuning", shelved: false,
            files: [{
              depot_path: "//depot/Game/Combat.cpp", rel_path: "Game/Combat.cpp",
              action: "edit", file_type: "text", have_rev: 2, head_rev: 4,
              other_lock: true, unresolved: true, overlaps: ["dev_audio"],
              added: 6, deleted: 2,
            }],
          },
          {
            change: "default", kind: "work", description: "", shelved: false,
            files: [{
              depot_path: "//depot/Game/Audio.cpp", rel_path: "Game/Audio.cpp",
              action: "edit", file_type: "text", have_rev: 1, head_rev: 1, overlaps: [],
            }],
          },
        ],
      },
      {
        workspace_id: "ws-2", name: "agent-ui", p4client: "dev_ui", role: "worker",
        root_path: "/work/ws-2", opened_total: 1,
        changelists: [
          {
            change: "600", kind: "work", description: "HUD", shelved: false,
            files: [{
              depot_path: "//depot/Game/Hud.cpp", rel_path: "Game/Hud.cpp",
              action: "edit", file_type: "text", have_rev: 1, head_rev: 1, overlaps: [],
            }],
          },
        ],
      },
    ],
    active_overlaps: [],
    pending_approvals: [],
  };

  const turn3 = { id: 30, logical_turn: 3, status: "done", is_live: false, file_count: 4, ended_at_ms: now - 10_000 };
  const recentData = {
    turn: turn3,
    available_turns: [turn3],
    files: [
      {
        workspace_id: "ws-1", workspace_name: "agent-combat", p4client: "dev_combat",
        depot_path: "//depot/Game/Combat.cpp", rel_path: "Game/Combat.cpp",
        action: "edit", is_opened: true, added: 6, deleted: 2,
        modified_at_ms: now - 15_000, baseline_source: "p4_have",
      },
      {
        workspace_id: "ws-1", workspace_name: "agent-combat", p4client: "dev_combat",
        depot_path: "//depot/Game/Audio.cpp", rel_path: "Game/Audio.cpp",
        action: "edit", is_opened: true, added: 2, deleted: 0,
        modified_at_ms: now - 20_000, baseline_source: "turn_start",
      },
      {
        workspace_id: "ws-1", workspace_name: "agent-combat", p4client: "dev_combat",
        depot_path: null, rel_path: "Notes/scratch.md",
        action: "add", is_opened: false, added: 10, deleted: 0,
        modified_at_ms: now - 25_000, baseline_source: "new_file",
      },
      {
        workspace_id: "ws-2", workspace_name: "agent-ui", p4client: "dev_ui",
        depot_path: "//depot/Game/Hud.cpp", rel_path: "Game/Hud.cpp",
        action: "edit", is_opened: true, added: 4, deleted: 1,
        modified_at_ms: now - 30_000, baseline_source: "turn_start",
      },
    ],
  };

  const { env, panel, cx } = makePanelFixture({
    tree: multiWsTree,
    recentByTurn: { 30: recentData },
    turns: [turn3],
  });
  const c = palette(true, "default");

  assert.equal(panel.recentHasMultiWs, true, "multi-workspace recent list must set recentHasMultiWs");
  assert.equal(panel.recentIsGrouped, true, "multi-CL recent list must set recentIsGrouped");

  // 1) recentFileRow: grouped multi-CL view omits redundant per-row CL pills (shown in group headers & tooltips),
  //    while preserving multi-ws pill, inherited overlaps/lock/outdated/unresolved, and p4_have fallback alert
  const combatRow = panel.recentFileBy.get("rf:ws-1\0Game/Combat.cpp");
  const combatNode = panel.recentFileRow(combatRow, FAKE_THEME, c);
  const combatText = collectNodeText(combatNode);
  const combatSvgs = collectNodeSvgs(combatNode);
  assert.equal(combatText.includes("CL #501"), false, "grouped recentFileRow must omit redundant CL #501 pill");
  assert.match(String(combatNode._tooltip || ""), /CL #501/, "tooltip must preserve CL #501 metadata");
  assert.ok(combatText.includes("agent-combat"), "expected multi-workspace pill when >1 ws");
  assert.ok(combatSvgs.includes("mods/perforce-sidecar/users.svg"), "expected inherited overlaps icon");
  assert.ok(combatSvgs.includes("mods/perforce-sidecar/lock.svg"), "expected inherited lock icon");
  assert.ok(combatSvgs.includes("mods/perforce-sidecar/outdated.svg"), "expected inherited outdated icon");
  assert.equal(
    combatSvgs.filter((s) => s === "mods/perforce-sidecar/alert.svg").length,
    1,
    "only unresolved should render alert.svg (p4_have fallback uses distinct clock.svg + P4~ pill)",
  );
  assert.ok(combatSvgs.includes("mods/perforce-sidecar/clock.svg"), "p4_have fallback must render distinct amber clock.svg");
  assert.ok(combatText.includes("P4~"), "p4_have fallback must render P4~ pill");
  assert.match(String(combatNode._tooltip || ""), /fell back to P4 have/i);

  // When flat (ungrouped), recentFileRow renders numbered CL, default CL, and unopened pills inline
  panel.recentIsGrouped = false;
  assert.ok(collectNodeText(panel.recentFileRow(combatRow, FAKE_THEME, c)).includes("CL #501"), "expected numbered CL pill when flat");
  const audioNode = panel.recentFileRow(panel.recentFileBy.get("rf:ws-1\0Game/Audio.cpp"), FAKE_THEME, c);
  assert.ok(collectNodeText(audioNode).includes("default"), "expected default CL pill when flat");
  const scratchNode = panel.recentFileRow(panel.recentFileBy.get("rf:ws-1\0Notes/scratch.md"), FAKE_THEME, c);
  assert.ok(collectNodeText(scratchNode).includes("unopened"), "expected unopened pill when flat");
  panel.recentIsGrouped = true;

  // 2) fileRow in All CLs: WCAG non-color-only clock SVG + T#3 badge (and Δ fallback when turn number absent)
  const treeCombatRow = panel.rows.find((r) => r.kind === "file" && r.fk === "ws-1\0//depot/Game/Combat.cpp");
  const fileNodeT3 = panel.fileRow(treeCombatRow, FAKE_THEME, c);
  assert.ok(collectNodeSvgs(fileNodeT3).includes("mods/perforce-sidecar/clock.svg"), "All CLs fileRow must render clock SVG");
  assert.ok(collectNodeText(fileNodeT3).includes("T#3"), "All CLs fileRow must render non-color T#3 text badge");

  panel.recentData = { ...recentData, turn: { ...recentData.turn, logical_turn: null } };
  const fileNodeDelta = panel.fileRow(treeCombatRow, FAKE_THEME, c);
  assert.ok(collectNodeSvgs(fileNodeDelta).includes("mods/perforce-sidecar/clock.svg"));
  assert.ok(collectNodeText(fileNodeDelta).includes("Δ"), "All CLs fileRow must render Δ when logical_turn is absent");
  panel.recentData = recentData;

  // 3) itemMenu("rf:...") offers "Reveal in All CLs" -> switches to All CLs, expands collapsed ancestors, selects file
  panel.setRecentMode("last-turn", cx);
  await cx.flush();
  panel.collapsed[panel.wsFoldKey("ws-1")] = true;
  panel.collapsed[panel.clFoldKey("ws-1", "501")] = true;
  panel.rebuild();

  panel.itemMenu("rf:ws-1\0Game/Combat.cpp");
  const ctxMenu = env.overlays.at(-1).props.menu;
  const revealIdx = ctxMenu.findIndex((m) => m.action === "reveal-all-cls" && m.label === "Reveal in All CLs");
  assert.ok(revealIdx >= 0, "expected Reveal in All CLs in recent file context menu");

  env.setProps({ menu: ctxMenu, overlay: "ov-ctx" });
  const ctxTree = env.copyMenu();
  findNodeById(ctxTree, `px-menu-${revealIdx}`)._onClick({}, cx);
  panel.pollSharedRequests(cx);
  await cx.flush();

  assert.equal(panel.recentMode, "all");
  assert.equal(panel.isWsCollapsed("ws-1"), false, "Reveal in All CLs must expand collapsed workspace");
  assert.equal(panel.isClCollapsed("ws-1", multiWsTree.workspaces[0].changelists[0]), false, "Reveal in All CLs must expand collapsed CL");
  assert.equal(panel.selKey, "ws-1\0//depot/Game/Combat.cpp");
});

test("GPUI panel.js: mode-strip count badge, auto-select confirmation, Esc close guard, sort cycling, and per-turn reviewed checkmarks", async () => {
  const { env, panel, cx } = makePanelFixture();

  // 1) Mode-strip Last Turn live file count badge renders while in All CLs
  assert.equal(panel.recentMode, "all");
  let tree = panel.render(cx);
  const lastTurnBtn = findNodeById(tree, "px-mode-last-turn");
  assert.ok(lastTurnBtn);
  assert.ok(collectNodeText(lastTurnBtn).includes("2"), "px-mode-last-turn must display live file count badge in All CLs");

  // 2) Auto-select on entering last-turn, first click confirms instead of collapsing, second click collapses
  panel.setRecentMode("last-turn", cx);
  await cx.flush();
  const firstFk = panel.recentRows[0].fk;
  assert.equal(panel.selKey, firstFk);
  assert.equal(panel.autoSelected, true);

  panel.itemClick(firstFk, cx);
  assert.equal(panel.selKey, firstFk, "clicking auto-selected row must confirm selection instead of collapsing");
  assert.equal(panel.autoSelected, false);

  panel.itemClick(firstFk, cx);
  assert.equal(panel.selKey, null, "clicking confirmed row must collapse inline diff");
  assert.equal(panel.userClosedDiffInRecent, true);

  // Stepping turns clears userClosedDiffInRecent and auto-selects first file of new turn
  panel.key({ key: "," }, cx);
  await cx.flush();
  assert.equal(panel.userClosedDiffInRecent, false);
  assert.equal(panel.selKey, "rf:ws-1\0Game/Combat.cpp");
  assert.equal(panel.autoSelected, true);

  // Pressing Esc sets userClosedDiffInRecent so subsequent refreshRecent does NOT re-open inline diff
  panel.key({ key: "escape" }, cx);
  assert.equal(panel.selKey, null);
  assert.equal(panel.userClosedDiffInRecent, true);
  panel.refreshRecent(cx, true);
  await cx.flush();
  assert.equal(panel.selKey, null, "refreshRecent must respect userClosedDiffInRecent after Esc");

  // Return to Turn #3 (2 files: Combat.cpp [risk=4, delta=8], Notes/scratch.md [risk=0, delta=20])
  panel.key({ key: "0" }, cx);
  await cx.flush();
  assert.equal(panel.recentRows.length, 2);

  // 3) Sort cycling via `o` and clicking px-recent-sort: recent -> path -> delta -> recent + localStorage persistence
  assert.equal(panel.recentSort, "recent");
  assert.equal(panel.recentRows[0].f.rel_path, "Game/Combat.cpp");

  panel.key({ key: "o" }, cx);
  assert.equal(panel.recentSort, "path");
  assert.equal(env.storage.get("px-sidecar-recent-sort:local"), "path");
  assert.equal(panel.recentRows[0].f.rel_path, "Game/Combat.cpp"); // opened CL #501 before unopened

  tree = panel.render(cx);
  const sortBtn = findNodeById(tree, "px-recent-sort");
  assert.ok(sortBtn);
  assert.equal(collectNodeText(sortBtn).join(""), "CL / Path");
  sortBtn._onClick({}, cx);
  assert.equal(panel.recentSort, "delta");
  assert.equal(env.storage.get("px-sidecar-recent-sort:local"), "delta");
  assert.equal(panel.recentRows[0].f.rel_path, "Notes/scratch.md", "delta sort must place +20 file before +6/-2 file");

  panel.key({ key: "o" }, cx);
  assert.equal(panel.recentSort, "recent");
  assert.equal(env.storage.get("px-sidecar-recent-sort:local"), "recent");

  // 4) Reviewed checkmarks (`v`), px-reviewed-progress (1/2, 2/2), and independent per-turn persistence
  panel.itemClick("rf:ws-1\0Game/Combat.cpp", cx);
  await cx.flush();
  panel.key({ key: "v" }, cx);
  assert.equal(panel.isFileReviewed(panel.recentFileBy.get("rf:ws-1\0Game/Combat.cpp")), true);

  const c = palette(true, "default");
  const reviewedRowNode = panel.recentFileRow(panel.recentFileBy.get("rf:ws-1\0Game/Combat.cpp"), FAKE_THEME, c);
  assert.ok(collectNodeSvgs(reviewedRowNode).includes("mods/perforce-sidecar/check.svg"));

  tree = panel.render(cx);
  assert.equal(collectNodeText(findNodeById(tree, "px-reviewed-progress")).join(""), "1/2");

  panel.key({ key: "j" }, cx);
  await cx.flush();
  panel.key({ key: "v" }, cx);
  tree = panel.render(cx);
  assert.equal(collectNodeText(findNodeById(tree, "px-reviewed-progress")).join(""), "2/2");

  // Step to Turn #2 -> same file Combat.cpp is NOT marked reviewed in Turn #2
  panel.key({ key: "," }, cx);
  await cx.flush();
  assert.equal(panel.isFileReviewed(panel.recentFileBy.get("rf:ws-1\0Game/Combat.cpp")), false);
  tree = panel.render(cx);
  assert.equal(findNodeById(tree, "px-reviewed-progress"), null);

  // Return to Turn #3 -> reviewed progress 2/2 is preserved
  panel.key({ key: "0" }, cx);
  await cx.flush();
  tree = panel.render(cx);
  assert.equal(collectNodeText(findNodeById(tree, "px-reviewed-progress")).join(""), "2/2");
});

test("GPUI panel.js: agent picker overlay, multi-agent (1/2) chip, visible checkpoint alert icon, pin/unpin, and no-agent chip", async () => {
  const terminals = [
    { id: "t1", agent: "claude", status: "working", turn: 3, cwd: "/work/ws-1" },
    { id: "t2", agent: "codex", status: "done", turn: 5, cwd: "/work/ws-1" },
  ];
  const { env, panel, cx } = makePanelFixture({
    terminals,
    panes: [
      { pane: "p1", tab: "t1", terminal: "t1", cwd: "/work/ws-1" },
      { pane: "p2", tab: "t1", terminal: "t2", cwd: "/work/ws-1" },
    ],
    focused: { space: "sp-1", pane: "p1", terminal: "t1", cwd: "/work/ws-1" },
  });

  panel.checkpointError = "px timed out";
  let tree = panel.render(cx);
  const chip = findNodeById(tree, "px-agent-chip");
  assert.ok(chip, "expected px-agent-chip");
  assert.match(collectNodeText(chip).join(""), /claude · t1 \(1\/2\)/, "expected (1/2) count with multiple agents");
  assert.ok(collectNodeSvgs(chip).includes("mods/perforce-sidecar/alert.svg"), "checkpointError must show visible alert SVG");
  assert.ok(collectNodeSvgs(chip).includes("mods/perforce-sidecar/chevron-down.svg"), "multi-agent chip must show picker chevron");
  assert.match(String(chip._tooltip || ""), /Checkpoint warning: px timed out/);

  // Click agent chip -> opens Agent Picker overlay with Auto-latch + both live agents
  chip._onClick({}, cx);
  assert.equal(env.overlays.length, 1);
  const pickerMenu = env.overlays[0].props.menu;
  const unpinIdx = pickerMenu.findIndex((m) => m.action === "unpin-agent" && m.label === "Auto-latch active terminal");
  const t2Idx = pickerMenu.findIndex((m) => m.action === "select-agent" && m.payload?.full === "t2");
  assert.ok(unpinIdx >= 0, "expected Auto-latch active terminal row");
  assert.ok(t2Idx >= 0, "expected codex · t2 row in agent picker");

  // Render overlay via copyMenu() and pin t2 via select-agent
  env.setProps({ menu: pickerMenu, overlay: "ov-agents" });
  let menuTree = env.copyMenu();
  findNodeById(menuTree, `px-menu-${t2Idx}`)._onClick({}, cx);
  panel.pollSharedRequests(cx);
  await cx.flush();
  assert.equal(panel.pinnedAgentAddr, "t2");
  assert.equal(panel.activeAgent?.full, "t2");

  // Re-open picker and click Auto-latch active terminal -> unpins back to focused agent t1
  tree = panel.render(cx);
  findNodeById(tree, "px-agent-chip")._onClick({}, cx);
  const pickerMenu2 = env.overlays.at(-1).props.menu;
  const unpinIdx2 = pickerMenu2.findIndex((m) => m.action === "unpin-agent");
  env.setProps({ menu: pickerMenu2, overlay: "ov-agents-2" });
  menuTree = env.copyMenu();
  findNodeById(menuTree, `px-menu-${unpinIdx2}`)._onClick({}, cx);
  panel.pollSharedRequests(cx);
  await cx.flush();
  assert.equal(panel.pinnedAgentAddr, null);
  assert.equal(panel.activeAgent?.full, "t1");

  // No active agent: px-no-agent-chip appears in last-turn mode, absent in All CLs
  env.setTerminals([]);
  env.setFocused(null);
  panel.activeAgent = null;
  panel.setRecentMode("last-turn", cx);
  await cx.flush();
  tree = panel.render(cx);
  assert.equal(findNodeById(tree, "px-agent-chip"), null);
  assert.ok(findNodeById(tree, "px-no-agent-chip"), "expected px-no-agent-chip in last-turn mode when no agent is active");

  panel.setRecentMode("all", cx);
  await cx.flush();
  tree = panel.render(cx);
  assert.equal(findNodeById(tree, "px-no-agent-chip"), null, "px-no-agent-chip must not clutter All CLs mode");
});

test("GPUI panel.js + diff.js: cross-pane nav contract, nonce dedup, remote-host isolation, and ? shortcuts overlay", async () => {
  const sharedState = new Map();
  const localFix = makePanelFixture({ sharedState, hostOn: null, spaceId: "sp-local" });
  const remoteFix = makePanelFixture({ sharedState, hostOn: "vps", spaceId: "sp-vps" });

  localFix.panel.setRecentMode("last-turn", localFix.cx);
  remoteFix.panel.setRecentMode("last-turn", remoteFix.cx);
  await localFix.cx.flush();
  await remoteFix.cx.flush();

  // Both panels publish host-scoped perforce-sidecar.nav cleanly
  const navAll = sharedState.get("perforce-sidecar.nav");
  assert.equal(navAll.byHost[""].total, 2);
  assert.equal(navAll.byHost[""].index, 0);
  assert.equal(navAll.byHost.vps.total, 2);
  assert.equal(navAll.byHost.vps.index, 0);

  // Remote DiffPane sends next / prev / toggle_reviewed -> remote Panel consumes once per nonce, local Panel ignores completely
  const remoteDiffEnv = loadDiffModule({
    sharedState,
    spaces: [{ id: "sp-vps", active: true, machine: "vps", tabs: [{ id: "tv", active: true }] }],
    props: { view: "diff", space: "sp-vps", on: "vps" },
  });
  const remoteDiffPane = new remoteDiffEnv.DiffPane();
  remoteDiffPane.init(remoteFix.cx);

  const localSelBefore = localFix.panel.selKey;
  assert.equal(remoteFix.panel.selKey, "rf:ws-1\0Game/Combat.cpp");

  // Remote j (next)
  remoteDiffPane.key({ key: "j" }, remoteFix.cx);
  localFix.panel.pollSharedRequests(localFix.cx);
  remoteFix.panel.pollSharedRequests(remoteFix.cx);
  await remoteFix.cx.flush();
  assert.equal(remoteFix.panel.selKey, "rf:ws-1\0Notes/scratch.md", "remote panel must consume remote DiffPane next request");
  assert.equal(localFix.panel.selKey, localSelBefore, "local panel must NEVER consume remote DiffPane nav requests");

  // Re-polling the exact same nonce must be a no-op
  remoteFix.panel.pollSharedRequests(remoteFix.cx);
  assert.equal(remoteFix.panel.selKey, "rf:ws-1\0Notes/scratch.md");

  // Remote v (toggle_reviewed)
  remoteDiffPane.key({ key: "v" }, remoteFix.cx);
  localFix.panel.pollSharedRequests(localFix.cx);
  remoteFix.panel.pollSharedRequests(remoteFix.cx);
  assert.equal(remoteFix.panel.isFileReviewed(remoteFix.panel.recentFileBy.get("rf:ws-1\0Notes/scratch.md")), true);
  assert.equal(localFix.panel.reviewedKeys.size, 0, "local panel reviewed state must remain untouched");

  // Re-polling same toggle_reviewed nonce must NOT double-toggle
  remoteFix.panel.pollSharedRequests(remoteFix.cx);
  assert.equal(remoteFix.panel.isFileReviewed(remoteFix.panel.recentFileBy.get("rf:ws-1\0Notes/scratch.md")), true);

  // Remote k (prev)
  remoteDiffPane.key({ key: "k" }, remoteFix.cx);
  remoteFix.panel.pollSharedRequests(remoteFix.cx);
  await remoteFix.cx.flush();
  assert.equal(remoteFix.panel.selKey, "rf:ws-1\0Game/Combat.cpp");

  // Panel `?` shortcut AND px-shortcuts-btn open categorized shortcuts overlay rendered cleanly by copyMenu() without clobbering clipboard
  localFix.panel.key({ key: "?" }, localFix.cx);
  assert.equal(localFix.env.overlays.length, 1);
  const panelTree = localFix.panel.render(localFix.cx);
  findNodeById(panelTree, "px-shortcuts-btn")._onClick({}, localFix.cx);
  assert.equal(localFix.env.overlays.length, 2);

  const shortcutsMenu = localFix.env.overlays[0].props.menu;
  assert.ok(shortcutsMenu.some((m) => m.header && m.label === "Navigation"));
  assert.ok(shortcutsMenu.some((m) => m.header && m.label === "Recent & Turn History"));
  assert.ok(shortcutsMenu.some((m) => m.shortcut === "0"));
  assert.ok(shortcutsMenu.some((m) => m.shortcut === "↑ / ↓ · j / k"));
  assert.ok(shortcutsMenu.some((m) => m.shortcut === "← / → · h / l"));
  assert.ok(shortcutsMenu.some((m) => m.shortcut === "T"));
  assert.ok(shortcutsMenu.some((m) => m.shortcut === "g"));

  localFix.env.setProps({ menu: shortcutsMenu, overlay: "ov-help" });
  const helpTree = localFix.env.copyMenu();
  const headerNode = findNodeById(helpTree, "px-menu-0");
  assert.equal(headerNode._onClick, null, "section headers must not register click handlers");
  const shortcutRowIdx = shortcutsMenu.findIndex((m) => m.shortcut === "↑ / ↓ · j / k");
  assert.ok(shortcutRowIdx > 0, "expected ↑ / ↓ · j / k shortcut row");
  findNodeById(helpTree, `px-menu-${shortcutRowIdx}`)._onClick({}, localFix.cx);
  assert.equal(localFix.env.closeOverlays, 1);
  assert.equal(localFix.cx.clipboard.length, 0, "clicking a shortcut row must close overlay without touching clipboard");
});

/* -------------------------------------------------------------------------- */
/* 19. Wave 3B: Wide Diff Pane diff.js Provenance, CTAs, Nav & Degradation    */
/* -------------------------------------------------------------------------- */

test("GPUI diff.js: provenance bar (exact, amber fallback, historical frozen), Review CL badges, and basisMeta merge", async () => {
  const sharedState = new Map();
  let diffRes = {
    lines: ["@@ -1,1 +1,2 @@", "+hello"],
    added: 1,
    deleted: 0,
    is_binary: false,
    basis_label: "Turn #3 (turn_start)",
    have_rev: 4,
  };
  const env = loadDiffModule({
    sharedState,
    spaces: [{ id: "sp-1", active: true, tabs: [{ id: "t1", active: true }] }],
    props: { view: "diff", space: "sp-1", on: null },
    fetchFileDiff: async () => diffRes,
  });
  const cx = makeTestCx();
  const pane = new env.DiffPane();
  pane.init(cx);

  // 1) Exact Turn #3 snapshot + Review CL badges
  sharedState.set("perforce-sidecar.selection", {
    byHost: {
      "": {
        on: null, cwd: "/work/ws-1", workspaceId: "ws-1", workspaceName: "agent-combat",
        client: "dev_combat", cl: "501", clKind: "review", clDesc: "Inspect dash",
        depot: "//depot/Game/Combat.cpp", rel: "Game/Combat.cpp", action: "edit",
        isOpened: true, haveRev: 4, headRev: 4,
        diffBasis: { mode: "recent", turnId: 30, sinceMs: null, label: "Turn #3", relPath: "Game/Combat.cpp" },
        basisMeta: { isHistorical: false, baselineSource: "turn_start" },
      },
    },
  });
  pane.render(cx);
  await cx.flush();
  let tree = pane.render(cx);
  assert.ok(findNodeById(tree, "pxd-provenance-bar"));
  assert.equal(collectNodeText(findNodeById(tree, "pxd-comparison")).join(""), "Turn #3 → Working copy");
  assert.equal(collectNodeText(findNodeById(tree, "pxd-provenance")).join(""), "Turn snapshot");
  assert.equal(findNodeById(tree, "pxd-review-cl-badge"), null, "duplicate pxd-review-cl-badge must not render in provenance bar");
  assert.equal(collectNodeText(findNodeById(tree, "pxd-header-review-badge")).join(""), "Review");
  assert.equal(findNodeById(tree, "pxd-historical-badge"), null);

  // 2) Amber p4_have fallback merged from sel.basisMeta + meta.basis_label
  diffRes = {
    lines: ["@@ -1,1 +1,2 @@", "+hello"],
    added: 1,
    deleted: 0,
    is_binary: false,
    basis_label: "Turn #3 (p4_have)",
    have_rev: 4,
  };
  sharedState.set("perforce-sidecar.selection", {
    byHost: {
      "": {
        on: null, cwd: "/work/ws-1", workspaceId: "ws-1", workspaceName: "agent-combat",
        client: "dev_combat", cl: "501", clKind: "work",
        depot: "//depot/Game/Combat.cpp", rel: "Game/Combat.cpp", action: "edit",
        isOpened: true, haveRev: 4, headRev: 4,
        diffBasis: { mode: "recent", turnId: 31, sinceMs: null, label: "Turn #3", relPath: "Game/Combat.cpp" },
        basisMeta: { isHistorical: false, baselineSource: "p4_have" },
      },
    },
  });
  pane.render(cx);
  await cx.flush();
  tree = pane.render(cx);
  const provBadge = findNodeById(tree, "pxd-provenance");
  assert.equal(collectNodeText(provBadge).join(""), "P4 have fallback");
  assert.ok(collectNodeSvgs(provBadge).includes("mods/perforce-sidecar/alert.svg"));
  assert.equal(collectNodeText(findNodeById(tree, "pxd-comparison")).join(""), "P4 have → Working copy (fallback)");

  // 3) Historical frozen turn from sel.basisMeta.isHistorical
  diffRes = {
    lines: ["@@ -1,1 +1,2 @@", "+hist"],
    added: 1,
    deleted: 0,
    is_binary: false,
    basis_label: "Turn #2 (turn_start)",
    have_rev: 4,
  };
  sharedState.set("perforce-sidecar.selection", {
    byHost: {
      "": {
        on: null, cwd: "/work/ws-1", workspaceId: "ws-1", workspaceName: "agent-combat",
        client: "dev_combat", cl: "501", clKind: "work",
        depot: "//depot/Game/Combat.cpp", rel: "Game/Combat.cpp", action: "edit",
        isOpened: true, haveRev: 4, headRev: 4,
        diffBasis: { mode: "recent", turnId: 20, sinceMs: null, label: "Turn #2", relPath: "Game/Combat.cpp" },
        basisMeta: { isHistorical: true, baselineSource: "turn_start" },
      },
    },
  });
  pane.render(cx);
  await cx.flush();
  tree = pane.render(cx);
  const histBadge = findNodeById(tree, "pxd-historical-badge");
  assert.ok(histBadge, "expected pxd-historical-badge for historical turn");
  assert.equal(collectNodeText(histBadge).join(""), "Historical · frozen at turn end");
  assert.equal(collectNodeText(findNodeById(tree, "pxd-comparison")).join(""), "Turn #2 start → end (frozen)");

  // 4) Rolling-window prior_rev provenance ("Since 14:22:00 UTC (prior_rev)")
  diffRes = {
    lines: ["@@ -1,1 +1,2 @@", "+win"],
    added: 1,
    deleted: 0,
    is_binary: false,
    basis_label: "Since 14:22:00 UTC (prior_rev)",
    have_rev: 4,
  };
  sharedState.set("perforce-sidecar.selection", {
    byHost: {
      "": {
        on: null, cwd: "/work/ws-1", workspaceId: "ws-1", workspaceName: "agent-combat",
        client: "dev_combat", cl: "501", clKind: "work",
        depot: "//depot/Game/Combat.cpp", rel: "Game/Combat.cpp", action: "edit",
        isOpened: true, haveRev: 4, headRev: 4,
        diffBasis: { mode: "recent", turnId: null, sinceMs: Date.now() - 900_000, label: "Last 15m", relPath: "Game/Combat.cpp" },
        basisMeta: { isHistorical: false, baselineSource: "prior_rev" },
      },
    },
  });
  pane.render(cx);
  await cx.flush();
  tree = pane.render(cx);
  assert.equal(collectNodeText(findNodeById(tree, "pxd-provenance")).join(""), "Prior snapshot");
  assert.equal(collectNodeText(findNodeById(tree, "pxd-comparison")).join(""), "Last 15m → Working copy");
  assert.equal(collectNodeSvgs(findNodeById(tree, "pxd-provenance")).includes("mods/perforce-sidecar/alert.svg"), false);
});

test("GPUI diff.js: state card empty turn-delta CTA (without mutating SELECTION) and error retry CTA", async () => {
  const sharedState = new Map();
  let shouldFail = false;
  const env = loadDiffModule({
    sharedState,
    spaces: [{ id: "sp-1", active: true, tabs: [{ id: "t1", active: true }] }],
    props: { view: "diff", space: "sp-1", on: null },
    fetchFileDiff: async () => {
      if (shouldFail) throw new Error("p4 server unreachable");
      return { lines: [], added: 0, deleted: 0, is_binary: false, note: null };
    },
  });
  const cx = makeTestCx();
  const pane = new env.DiffPane();
  pane.init(cx);

  sharedState.set("perforce-sidecar.selection", {
    byHost: {
      "": {
        on: null, cwd: "/work/ws-1", workspaceId: "ws-1", workspaceName: "agent-combat",
        client: "dev_combat", cl: "501", depot: "//depot/Game/Combat.cpp", rel: "Game/Combat.cpp",
        action: "edit", isOpened: true,
        diffBasis: { mode: "recent", turnId: 30, sinceMs: null, label: "Turn #3", relPath: "Game/Combat.cpp" },
      },
    },
  });

  pane.render(cx);
  await cx.flush();
  let tree = pane.render(cx);
  const text = collectNodeText(tree).join(" ");
  assert.ok(text.includes("No Content Changes in Turn #3"), "expected turn-aware empty title");
  assert.ok(text.includes("No content changes recorded for this file in Turn #3."), "expected turn-aware empty note");

  const switchBtn = findNodeById(tree, "pxd-state-switch-basis");
  assert.ok(switchBtn, "expected pxd-state-switch-basis CTA button");
  assert.equal(collectNodeText(switchBtn).join(""), "Compare against P4 Have (d)");

  const selWritesBefore = env.sharedWrites.filter((w) => w.key === "perforce-sidecar.selection").length;
  switchBtn._onClick({}, cx);
  await cx.flush();
  assert.equal(pane.basisOverride, "p4_have");
  assert.equal(env.diffLoads.length, 2);
  assert.equal(
    env.sharedWrites.filter((w) => w.key === "perforce-sidecar.selection").length,
    selWritesBefore,
    "clicking pxd-state-switch-basis must never mutate SELECTION",
  );

  // Error card shows pxd-state-retry CTA button and clicking retries fetchFileDiff
  shouldFail = true;
  pane.refresh(cx);
  await cx.flush();
  tree = pane.render(cx);
  assert.ok(collectNodeText(tree).join(" ").includes("Unable to Load Diff"));
  const retryBtn = findNodeById(tree, "pxd-state-retry");
  assert.ok(retryBtn, "expected pxd-state-retry CTA button on error card");

  shouldFail = false;
  const loadsBeforeRetry = env.diffLoads.length;
  retryBtn._onClick({}, cx);
  await cx.flush();
  assert.equal(env.diffLoads.length, loadsBeforeRetry + 1);
  assert.equal(pane.error, null);
});

test("GPUI diff.js: pxd-file-nav, pxd-reviewed-toggle, j/k/v write nav-request with ZERO SELECTION writes, plus ? overlay & graceful degradation", async () => {
  const sharedState = new Map();
  const env = loadDiffModule({
    sharedState,
    spaces: [{ id: "sp-1", active: true, tabs: [{ id: "t1", active: true }] }],
    props: { view: "diff", space: "sp-1", on: null },
  });
  const cx = makeTestCx();
  cx.clipboard = [];
  cx.write_to_clipboard = (txt) => { cx.clipboard.push(txt); };

  const pane = new env.DiffPane();
  pane.init(cx);

  sharedState.set("perforce-sidecar.selection", {
    byHost: {
      "": {
        on: null, cwd: "/work/ws-1", workspaceId: "ws-1", workspaceName: "agent-combat",
        client: "dev_combat", cl: "501", depot: "//depot/Game/Combat.cpp", rel: "Game/Combat.cpp",
        action: "edit", isOpened: true,
        diffBasis: { mode: "recent", turnId: 30, sinceMs: null, label: "Turn #3", relPath: "Game/Combat.cpp" },
      },
    },
  });
  sharedState.set("perforce-sidecar.nav", {
    byHost: {
      "": { index: 1, total: 3, mode: "last-turn", reviewed: false, canPrev: true, canNext: true },
    },
  });

  pane.render(cx);
  await cx.flush();
  const tree = pane.render(cx);

  const fileNav = findNodeById(tree, "pxd-file-nav");
  assert.ok(fileNav, "expected pxd-file-nav when nav.total > 1");
  assert.ok(collectNodeText(fileNav).join(" ").includes("File 2/3"));
  const prevBtn = findNodeById(tree, "pxd-prev-file");
  const nextBtn = findNodeById(tree, "pxd-next-file");
  const revBtn = findNodeById(tree, "pxd-reviewed-toggle");
  assert.ok(prevBtn && nextBtn && revBtn);

  const assertNavAction = (trigger, expectedAction, prevNonce) => {
    trigger();
    const req = sharedState.get("perforce-sidecar.nav-request");
    assert.equal(req.action, expectedAction);
    assert.equal(req.hostKey, "");
    assert.equal(req.host, "");
    assert.ok(req.nonce > prevNonce, "nav-request nonce must strictly increase");
    return req.nonce;
  };

  let lastNonce = 0;
  lastNonce = assertNavAction(() => prevBtn._onClick({}, cx), "prev", lastNonce);
  lastNonce = assertNavAction(() => nextBtn._onClick({}, cx), "next", lastNonce);
  lastNonce = assertNavAction(() => revBtn._onClick({}, cx), "toggle_reviewed", lastNonce);
  lastNonce = assertNavAction(() => pane.key({ key: "j" }, cx), "next", lastNonce);
  lastNonce = assertNavAction(() => pane.key({ key: "k" }, cx), "prev", lastNonce);
  lastNonce = assertNavAction(() => pane.key({ key: "v" }, cx), "toggle_reviewed", lastNonce);

  assert.equal(
    env.sharedWrites.filter((w) => w.key === "perforce-sidecar.selection").length,
    0,
    "DiffPane navigation and reviewed actions must NEVER write to perforce-sidecar.selection",
  );

  // `?` and `pxd-help` open shortcuts overlay cleanly and render via panel.js copyMenu() without clobbering clipboard
  pane.key({ key: "?" }, cx);
  assert.equal(env.overlays.length, 1);
  findNodeById(tree, "pxd-help")._onClick({}, cx);
  assert.equal(env.overlays.length, 2);

  const diffHelpMenu = env.overlays[0].props.menu;
  assert.ok(diffHelpMenu.some((m) => m.header && m.label === "Navigation"));
  assert.ok(diffHelpMenu.some((m) => m.shortcut === "j / k"));

  const panelEnv = loadPanelModule({ props: { menu: diffHelpMenu, overlay: "ov-diff-help" } });
  const diffHelpTree = panelEnv.copyMenu();
  assert.equal(findNodeById(diffHelpTree, "px-menu-0")._onClick, null, "diff shortcuts section header must not be clickable");
  const rowIdx = diffHelpMenu.findIndex((m) => m.shortcut === "j / k");
  findNodeById(diffHelpTree, `px-menu-${rowIdx}`)._onClick({}, cx);
  assert.equal(panelEnv.closeOverlays, 1);
  assert.equal(cx.clipboard.length, 0, "clicking diff shortcuts row must NOT clobber clipboard");

  // Also verify copyMenu handles legacy action: "noop" safely without clobbering clipboard
  panelEnv.setProps({ menu: [{ label: "Noop row", action: "noop", text: "should-not-copy" }], overlay: "ov-noop" });
  findNodeById(panelEnv.copyMenu(), "px-menu-0")._onClick({}, cx);
  assert.equal(panelEnv.closeOverlays, 2);
  assert.equal(cx.clipboard.length, 0, "noop menu item must close overlay without writing to clipboard");

  // Graceful degradation when openOverlay is unavailable
  const degradedShared = new Map();
  degradedShared.set("perforce-sidecar.selection", {
    byHost: {
      "": {
        on: null, cwd: "/work/ws-1", workspaceId: "ws-1", workspaceName: "agent-combat",
        client: "dev_combat", cl: "501", depot: "//depot/Game/Combat.cpp", rel: "Game/Combat.cpp",
        action: "edit", isOpened: true,
        diffBasis: { mode: "recent", turnId: 20, sinceMs: null, label: "Turn #2", relPath: "Game/Combat.cpp" },
        basisMeta: { isHistorical: true, baselineSource: "p4_have" },
      },
    },
  });
  const degradedEnv = loadDiffModule({
    sharedState: degradedShared,
    openOverlay: undefined,
    spaces: [{ id: "sp-1", active: true, tabs: [{ id: "t1", active: true }] }],
    props: { view: "diff", space: "sp-1", on: null },
    fetchFileDiff: async () => ({
      lines: ["@@ -1,1 +1,2 @@", "+fallback"],
      added: 1,
      deleted: 0,
      is_binary: false,
      basis_label: "Turn #2 (p4_have)",
    }),
  });
  const degradedPane = new degradedEnv.DiffPane();
  degradedPane.init(cx);
  degradedPane.render(cx);
  await cx.flush();
  const degTree = degradedPane.render(cx);
  assert.equal(collectNodeText(findNodeById(degTree, "pxd-provenance")).join(""), "P4 have fallback");
  assert.equal(collectNodeText(findNodeById(degTree, "pxd-comparison")).join(""), "P4 have → Turn #2 end (fallback)");
  assert.doesNotThrow(() => degradedPane.key({ key: "?" }, cx));
  assert.doesNotThrow(() => findNodeById(degTree, "pxd-help")._onClick({}, cx));
});

/* -------------------------------------------------------------------------- */
/* 20. Round 1 Root-Cause Regression Tests (panel.js & diff.js)               */
/* -------------------------------------------------------------------------- */

test("GPUI panel.js R1: rolling-window (5m/15m/1h) -> All CLs triggers refreshRecent and prevents stale badge bleed", async () => {
  const now = Date.now();
  const turns = [
    { id: 30, logical_turn: 3, status: "done", is_live: false, file_count: 1, ended_at_ms: now - 30_000, agent_name: "claude", terminal_id: "t1" },
  ];
  const latestTurnData = {
    turn: turns[0],
    available_turns: turns,
    files: [
      {
        workspace_id: "ws-1", workspace_name: "agent-combat", p4client: "dev_combat",
        depot_path: "//depot/Game/Combat.cpp", rel_path: "Game/Combat.cpp",
        action: "edit", is_opened: true, added: 6, deleted: 2,
        modified_at_ms: now - 35_000, baseline_source: "turn_start",
      },
    ],
  };
  const rollingWindowData = (win) => ({
    turn: null,
    effective_window: win,
    available_turns: turns,
    files: [
      {
        workspace_id: "ws-1", workspace_name: "agent-combat", p4client: "dev_combat",
        depot_path: "//depot/Game/Combat.cpp", rel_path: "Game/Combat.cpp",
        action: "edit", is_opened: true, added: 6, deleted: 2,
        modified_at_ms: now - 35_000, baseline_source: "prior_rev",
      },
      {
        workspace_id: "ws-1", workspace_name: "agent-combat", p4client: "dev_combat",
        depot_path: "//depot/Game/Audio.cpp", rel_path: "Game/Audio.cpp",
        action: "edit", is_opened: true, added: 9, deleted: 0,
        modified_at_ms: now - 45_000, baseline_source: "prior_rev",
      },
    ],
  });

  let holdLastTurn = false;
  let resolveLastTurn = null;
  const { env, panel, cx } = makePanelFixture({
    turns,
    recentByTurn: { 30: latestTurnData },
    fetchRecent: async (_target, rOpts) => {
      if (rOpts?.window === "5m" || rOpts?.window === "15m" || rOpts?.window === "1h") {
        return rollingWindowData(rOpts.window);
      }
      if (holdLastTurn) {
        return new Promise((resolve) => { resolveLastTurn = () => resolve(latestTurnData); });
      }
      return latestTurnData;
    },
  });
  const c = palette(true, "default");

  // Switch to 15m rolling window (turn: null, 2 files)
  panel.setRecentMode("15m", cx);
  await cx.flush();
  assert.equal(panel.recentMode, "15m");
  assert.equal(panel.recentData.turn, null);
  assert.equal(panel.recentRows.length, 2);

  // Switch back to All CLs while keeping the refreshed last-turn fetch in flight
  holdLastTurn = true;
  const fetchesBefore = env.recentFetches.length;
  panel.setRecentMode("all", cx);
  assert.equal(panel.recentMode, "all");
  assert.equal(env.recentFetches.length, fetchesBefore + 1, "returning from 15m to All CLs must immediately trigger refreshRecent");
  assert.equal(env.recentFetches.at(-1).opts.window, "last-turn");
  assert.equal(env.recentFetches.at(-1).opts.turnId, null);

  // While recentData still holds the 15m rolling-window snapshot (turn: null, 2 files):
  assert.equal(panel.recentData.turn, null);
  const treeDuringFlight = panel.render(cx);
  const lastTurnBtn = findNodeById(treeDuringFlight, "px-mode-last-turn");
  assert.ok(lastTurnBtn);
  assert.equal(
    collectNodeText(lastTurnBtn).includes("2"),
    false,
    "px-mode-last-turn must NOT show stale rolling-window count (2) while turn is null",
  );

  const treeCombatRow = panel.rows.find((r) => r.kind === "file" && r.fk === "ws-1\0//depot/Game/Combat.cpp");
  const fileNode = panel.fileRow(treeCombatRow, FAKE_THEME, c);
  assert.equal(
    collectNodeText(fileNode).includes("Δ"),
    false,
    "All CLs fileRow must NOT bleed stale Δ badge from rolling-window snapshot",
  );
  assert.equal(
    collectNodeSvgs(fileNode).includes("mods/perforce-sidecar/clock.svg"),
    false,
    "All CLs fileRow must NOT render clock SVG while recentData is a rolling-window snapshot",
  );
  assert.equal(panel.availableRecentBasis(treeCombatRow), null, "All CLs must not expose rolling-window basis");

  // Resolve in-flight refresh -> fresh Turn #3 snapshot restores exact badge & count
  holdLastTurn = false;
  resolveLastTurn();
  await cx.flush();
  const treeAfter = panel.render(cx);
  assert.ok(collectNodeText(findNodeById(treeAfter, "px-mode-last-turn")).includes("1"));
  const freshFileNode = panel.fileRow(treeCombatRow, FAKE_THEME, c);
  assert.ok(collectNodeText(freshFileNode).includes("T#3"));

  // Also verify 5m and 1h trigger refreshRecent when returning to All CLs
  for (const win of ["5m", "1h"]) {
    panel.setRecentMode(win, cx);
    await cx.flush();
    const before = env.recentFetches.length;
    panel.setRecentMode("all", cx);
    await cx.flush();
    assert.equal(env.recentFetches.length, before + 1, `returning from ${win} to All CLs must refresh latest turn`);
    assert.equal(env.recentFetches.at(-1).opts.window, "last-turn");
  }
});

test("GPUI panel.js R1: scrollable copyMenu() for >9 turns (openTurnPicker virtual list + scrollbar + click guards)", async () => {
  const now = Date.now();
  const turns = Array.from({ length: 12 }, (_, idx) => {
    const logical = 12 - idx;
    return {
      id: logical * 10,
      logical_turn: logical,
      status: "done",
      is_live: false,
      file_count: (logical % 3) + 1,
      ended_at_ms: now - (idx + 1) * 60_000,
      agent_name: "claude",
      terminal_id: "t1",
    };
  });
  const recentByTurn = {};
  for (const t of turns) {
    recentByTurn[t.id] = {
      turn: t,
      available_turns: turns,
      files: [
        {
          workspace_id: "ws-1", workspace_name: "agent-combat", p4client: "dev_combat",
          depot_path: "//depot/Game/Combat.cpp", rel_path: "Game/Combat.cpp",
          action: "edit", is_opened: true, added: t.logical_turn, deleted: 0,
          modified_at_ms: t.ended_at_ms, baseline_source: "turn_start",
        },
      ],
    };
  }

  const { env, panel, cx } = makePanelFixture({
    turns,
    recentByTurn,
    fetchRecent: async (_target, rOpts) => recentByTurn[rOpts?.turnId ?? turns[0].id],
  });

  panel.setRecentMode("last-turn", cx);
  await cx.flush();

  panel.openTurnPicker();
  assert.equal(env.overlays.length, 1);
  const pickerMenu = env.overlays[0].props.menu;
  assert.equal(pickerMenu.length, 13, "expected 1 header + 12 turn rows");

  env.setProps({ menu: pickerMenu, overlay: "ov-12-turns" });
  const menuTree = env.copyMenu();

  const vlists = findAllNodes(menuTree, (n) => n._tag === "v_virtual_list" && n._id === "px-menu-list");
  const scrollbars = findAllNodes(menuTree, (n) => n._tag === "scrollbar" && n._id === "px-menu-list");
  assert.equal(vlists.length, 1, "copyMenu() with >9 turns must render v_virtual_list('px-menu-list')");
  assert.equal(scrollbars.length, 1, "copyMenu() with >9 turns must render Scrollbar.vertical('px-menu-list')");

  const vlist = vlists[0];
  assert.equal(vlist._count, pickerMenu.length);
  assert.equal(typeof vlist._onItemClick, "function", "px-menu-list must register on_item_click handler");

  // Rendered virtual-list rows must NOT attach nested on_click handlers
  const renderedRows = vlist._renderRange({ start: 0, end: 4 });
  assert.equal(renderedRows.length, 4);
  for (const row of renderedRows) {
    assert.equal(row._onClick, null, "virtual-list menu rows must use on_item_click, not row on_click");
  }

  // Clicking header item (index 0) is a no-op
  const closeBeforeHeader = env.closeOverlays;
  vlist._onItemClick("0", cx);
  assert.equal(env.closeOverlays, closeBeforeHeader, "clicking header row in scrollable copyMenu must be a no-op");
  assert.equal(env.sharedState.get("perforce-sidecar.panel-action"), undefined);

  // Clicking Turn #5 via on_item_click dispatches select-turn with turnId=50
  const turn5Idx = pickerMenu.findIndex((m) => String(m.label || "").includes("Turn #5"));
  assert.ok(turn5Idx > 0);
  vlist._onItemClick(String(turn5Idx), cx);
  assert.equal(env.closeOverlays, closeBeforeHeader + 1);
  const act = env.sharedState.get("perforce-sidecar.panel-action");
  assert.equal(act.action, "select-turn");
  assert.equal(act.turnId, 50);

  // Clicking a disabled item inside a scrollable copyMenu() is also a no-op
  const menuWithDisabled = [
    ...pickerMenu.slice(0, 1),
    { label: "Unavailable turn", sublabel: "Pruned", disabled: true, action: "select-turn", host: "", payload: { turnId: 999 } },
    ...pickerMenu.slice(1),
  ];
  env.setProps({ menu: menuWithDisabled, overlay: "ov-disabled" });
  const disabledTree = env.copyMenu();
  const disabledVlist = findAllNodes(disabledTree, (n) => n._tag === "v_virtual_list" && n._id === "px-menu-list")[0];
  const closeBeforeDisabled = env.closeOverlays;
  const prevNonce = env.sharedState.get("perforce-sidecar.panel-action").nonce;
  disabledVlist._onItemClick("1", cx);
  assert.equal(env.closeOverlays, closeBeforeDisabled, "clicking disabled row in scrollable copyMenu must be a no-op");
  assert.equal(env.sharedState.get("perforce-sidecar.panel-action").nonce, prevNonce);
});

test("GPUI panel.js R1: in-flight turn switch shows #px-turn-loading spinner and optimistic Turn #2 label", async () => {
  const { panel, cx } = makePanelFixture();
  panel.setRecentMode("last-turn", cx);
  await cx.flush();

  // Cached recentData is Turn #3 (id 30); simulate in-flight switch to Turn #2 (id 20)
  assert.equal(panel.recentData.turn.id, 30);
  panel.recentBusy = true;
  panel.recentTurnId = 20;

  let tree = panel.render(cx);
  const loadingNode = findNodeById(tree, "px-turn-loading");
  assert.ok(loadingNode, "expected #px-turn-loading while recentBusy is true");
  assert.ok(
    collectNodeSvgs(loadingNode).includes("mods/perforce-sidecar/spinner.svg"),
    "#px-turn-loading must render spinner.svg",
  );
  const triggerText = collectNodeText(findNodeById(tree, "px-turn-picker-trigger")).join(" ");
  assert.match(triggerText, /Turn #2 · 2\/3/, "renderTurnBar must optimistically show Turn #2 instead of stale Turn #3");
  assert.doesNotMatch(triggerText, /Turn #3/);
  assert.ok(findNodeById(tree, "px-turn-historical"), "Historical pill must align with optimistic Turn #2");

  // Reverse optimistic transition: cached Turn #2 while jumping back to latest (recentTurnId = null)
  panel.recentData = { ...panel.recentData, turn: panel.recentData.available_turns[1] };
  panel.recentTurnId = null;
  panel.recentBusy = true;
  tree = panel.render(cx);
  assert.ok(findNodeById(tree, "px-turn-loading"));
  assert.match(collectNodeText(findNodeById(tree, "px-turn-picker-trigger")).join(" "), /Turn #3 · 1\/3/);
  assert.equal(findNodeById(tree, "px-turn-historical"), null);
});

test("GPUI panel.js R1: inline segmented basis control no-op on active pill & error Retry CTA in renderDiffEmpty", async () => {
  let shouldFail = false;
  const { env, panel, cx } = makePanelFixture({
    fetchFileDiff: async () => {
      if (shouldFail) throw new Error("p4 server unreachable");
      return { lines: ["@@ -1,1 +1,2 @@", "+ok"], added: 1, deleted: 0, is_binary: false, basis_label: "Turn #3 (turn_start)" };
    },
  });

  panel.setRecentMode("last-turn", cx);
  await cx.flush();
  assert.equal(panel.diffBasisMode, "recent");

  // 1) Clicking already-active px-diff-basis-toggle must NOT flip diffBasisMode or reload diff
  let tree = panel.render(cx);
  const loadsBeforeActive = env.diffLoads.length;
  findNodeById(tree, "px-diff-basis-toggle")._onClick({}, cx);
  await cx.flush();
  assert.equal(panel.diffBasisMode, "recent", "clicking already-active px-diff-basis-toggle must not flip basis");
  assert.equal(env.diffLoads.length, loadsBeforeActive, "clicking already-active px-diff-basis-toggle must not reload diff");

  // Clicking inactive px-diff-basis-alt switches cleanly to p4_have
  findNodeById(tree, "px-diff-basis-alt")._onClick({}, cx);
  await cx.flush();
  assert.equal(panel.diffBasisMode, "p4_have");
  assert.equal(env.diffLoads.length, loadsBeforeActive + 1);

  // Clicking already-active px-diff-basis-toggle in p4_have mode is also a no-op
  tree = panel.render(cx);
  const loadsBeforeHaveActive = env.diffLoads.length;
  findNodeById(tree, "px-diff-basis-toggle")._onClick({}, cx);
  await cx.flush();
  assert.equal(panel.diffBasisMode, "p4_have");
  assert.equal(env.diffLoads.length, loadsBeforeHaveActive);

  // Clicking inactive px-diff-basis-alt switches cleanly back to recent
  findNodeById(tree, "px-diff-basis-alt")._onClick({}, cx);
  await cx.flush();
  assert.equal(panel.diffBasisMode, "recent");
  assert.equal(env.diffLoads.length, loadsBeforeHaveActive + 1);

  // 2) Error state with selBasis renders #px-diff-empty-retry (NOT #px-diff-empty-switch-basis)
  shouldFail = true;
  panel.loadDiff(cx);
  await cx.flush();
  assert.equal(panel.diff.error, true);

  tree = panel.render(cx);
  const retryBtn = findNodeById(tree, "px-diff-empty-retry");
  assert.ok(retryBtn, "error state in renderDiffEmpty must render #px-diff-empty-retry");
  assert.equal(collectNodeText(retryBtn).join(""), "Retry");
  assert.equal(
    findNodeById(tree, "px-diff-empty-switch-basis"),
    null,
    "error state in renderDiffEmpty must NOT render #px-diff-empty-switch-basis",
  );

  // Clicking #px-diff-empty-retry triggers loadDiff and recovers
  shouldFail = false;
  const loadsBeforeRetry = env.diffLoads.length;
  retryBtn._onClick({}, cx);
  await cx.flush();
  assert.equal(env.diffLoads.length, loadsBeforeRetry + 1, "clicking #px-diff-empty-retry must trigger loadDiff");
  assert.equal(panel.diff.error, false);
});

test("GPUI panel.js R1: single diff load on Reveal in All CLs & ancestor unfold + scroll on Recent -> All CLs", async () => {
  const { env, panel, cx } = makePanelFixture();
  const cl501 = panel.tree.workspaces[0].changelists[0];

  // 1) Reveal in All CLs triggers fetchFileDiff exactly ONCE
  panel.setRecentMode("last-turn", cx);
  await cx.flush();
  assert.equal(panel.selKey, "rf:ws-1\0Game/Combat.cpp");

  const loadsBeforeReveal = env.diffLoads.length;
  panel.itemMenu("rf:ws-1\0Game/Combat.cpp");
  const ctxMenu = env.overlays.at(-1).props.menu;
  const revealIdx = ctxMenu.findIndex((m) => m.action === "reveal-all-cls");
  assert.ok(revealIdx >= 0);

  env.setProps({ menu: ctxMenu, overlay: "ov-reveal-once" });
  findNodeById(env.copyMenu(), `px-menu-${revealIdx}`)._onClick({}, cx);
  panel.pollSharedRequests(cx);
  await cx.flush();

  assert.equal(panel.recentMode, "all");
  assert.equal(panel.selKey, "ws-1\0//depot/Game/Combat.cpp");
  assert.equal(
    env.diffLoads.length,
    loadsBeforeReveal + 1,
    "Reveal in All CLs must trigger fetchFileDiff exactly ONCE (not twice)",
  );

  // 2) Switching setRecentMode("all", cx) unfolds collapsed workspace & CL ancestors and scrolls to selected file
  panel.setRecentMode("last-turn", cx);
  await cx.flush();
  assert.equal(panel.selKey, "rf:ws-1\0Game/Combat.cpp");

  panel.collapsed[panel.wsFoldKey("ws-1")] = true;
  panel.collapsed[panel.clFoldKey("ws-1", "501")] = true;
  panel.rebuild();
  assert.equal(panel.isWsCollapsed("ws-1"), true);
  assert.equal(panel.isClCollapsed("ws-1", cl501), true);

  panel.scroll.scrolledTo.length = 0;
  panel.setRecentMode("all", cx);
  await cx.flush();

  assert.equal(panel.isWsCollapsed("ws-1"), false, "setRecentMode('all') must expand collapsed workspace ancestor");
  assert.equal(panel.isClCollapsed("ws-1", cl501), false, "setRecentMode('all') must expand collapsed CL ancestor");
  assert.equal(panel.selKey, "ws-1\0//depot/Game/Combat.cpp");
  const expectedRowIdx = panel.rows.findIndex((r) => r.kind === "file" && r.fk === "ws-1\0//depot/Game/Combat.cpp");
  assert.ok(expectedRowIdx >= 0);
  assert.ok(
    panel.scroll.scrolledTo.some((s) => s.idx === expectedRowIdx),
    "setRecentMode('all') must scroll to the selected file after expanding collapsed ancestors",
  );
});

test("GPUI panel.js R1: single-agent picker without pinning, #px-checkpoint-warn when activeAgent is null, and v no-op in All CLs", async () => {
  const { env, panel, cx } = makePanelFixture();

  // 1) Single live unpinned agent: clicking px-agent-chip opens Agent Picker without pinning pinnedAgentAddr
  assert.equal(panel.pinnedAgentAddr, null);
  let tree = panel.render(cx);
  const chip = findNodeById(tree, "px-agent-chip");
  assert.ok(chip);
  assert.ok(collectNodeSvgs(chip).includes("mods/perforce-sidecar/chevron-down.svg"));

  chip._onClick({}, cx);
  assert.equal(env.overlays.length, 1, "clicking single-agent px-agent-chip must open Agent Picker overlay");
  assert.equal(panel.pinnedAgentAddr, null, "opening single-agent picker must NOT pin pinnedAgentAddr");
  const pickerMenu = env.overlays[0].props.menu;
  assert.ok(pickerMenu.some((m) => m.action === "unpin-agent" && m.active === true));
  assert.ok(pickerMenu.some((m) => m.action === "select-agent" && m.payload?.full === "t1"));

  // 2) activeAgent === null with checkpointError renders #px-checkpoint-warn with alert.svg and tooltip
  env.setTerminals([]);
  env.setFocused(null);
  panel.activeAgent = null;
  panel.checkpointError = "px timed out";

  tree = panel.render(cx);
  assert.equal(findNodeById(tree, "px-agent-chip"), null);
  const warnNode = findNodeById(tree, "px-checkpoint-warn");
  assert.ok(warnNode, "renderModeStrip must render #px-checkpoint-warn when activeAgent is null and checkpointError is set");
  assert.ok(collectNodeSvgs(warnNode).includes("mods/perforce-sidecar/alert.svg"));
  assert.match(String(warnNode._tooltip || ""), /px timed out/);
  // Clicking #px-checkpoint-warn dismisses the stale checkpoint error cleanly
  assert.equal(typeof warnNode._onClick, "function", "#px-checkpoint-warn must be click-to-dismiss");
  warnNode._onClick({}, cx);
  assert.equal(panel.checkpointError, null, "clicking #px-checkpoint-warn must clear checkpointError");
  assert.equal(findNodeById(panel.render(cx), "px-checkpoint-warn"), null);

  // 3) Pressing `v` in All CLs mode must NOT mutate reviewedKeys or NAV_STATE.reviewed
  panel.select(panel.fileBy.get("ws-1\0//depot/Game/Combat.cpp"));
  assert.equal(panel.recentMode, "all");
  assert.equal(panel.reviewedKeys.size, 0);
  assert.equal(env.sharedState.get("perforce-sidecar.nav").byHost[""].reviewed, false);

  panel.key({ key: "v" }, cx);
  assert.equal(panel.reviewedKeys.size, 0, "pressing v in All CLs must NOT mutate reviewedKeys");
  assert.equal(env.sharedState.get("perforce-sidecar.nav").byHost[""].reviewed, false, "pressing v in All CLs must NOT mutate NAV_STATE.reviewed");
});

test("GPUI panel.js R1: WCAG 1.4.1 zero color-only status dots across agent chip, mode strip, wsPill, and turn bar", async () => {
  const now = Date.now();
  const multiWsTree = {
    workspaces: [
      {
        workspace_id: "ws-1", name: "agent-combat", p4client: "dev_combat", role: "worker",
        root_path: "/work/ws-1", opened_total: 1,
        changelists: [{
          change: "501", kind: "work", description: "Combat", shelved: false,
          files: [{ depot_path: "//depot/Game/Combat.cpp", rel_path: "Game/Combat.cpp", action: "edit", overlaps: ["dev_other"] }],
        }],
      },
      {
        workspace_id: "ws-2", name: "agent-ui", p4client: "dev_ui", role: "worker",
        root_path: "/work/ws-2", opened_total: 1,
        changelists: [{
          change: "502", kind: "work", description: "UI", shelved: false,
          files: [{ depot_path: "//depot/Game/Hud.cpp", rel_path: "Game/Hud.cpp", action: "edit", overlaps: [] }],
        }],
      },
    ],
    active_overlaps: [{ depot_path: "//depot/Game/Combat.cpp", primary_client: "dev_combat", conflicting_client: "dev_other" }],
    pending_approvals: [],
  };

  const { env, panel, cx } = makePanelFixture({ tree: multiWsTree });

  // Static audit: zero .rounded_full() bare status dots in panel.js or diff.js
  const panelSrc = fs.readFileSync(path.join(MOD_DIR, "panel.js"), "utf8");
  const diffSrc = fs.readFileSync(path.join(MOD_DIR, "diff.js"), "utf8");
  assert.equal(/\.rounded_full\s*\(/.test(panelSrc), false, "panel.js must not render bare rounded_full color-only dots");
  assert.equal(/\.rounded_full\s*\(/.test(diffSrc), false, "diff.js must not render bare rounded_full color-only dots");
  const fixedDotRe = /\.size\(\s*[456]\s*\)(?:\.[a-zA-Z0-9_]+\([^)]*\))*\.rounded\(\s*[234]\s*\)/;
  assert.equal(fixedDotRe.test(panelSrc), false, "panel.js must not render fixed-radius color-only status dots");
  assert.equal(fixedDotRe.test(diffSrc), false, "diff.js must not render fixed-radius color-only status dots");

  // 1) px-agent-chip renders distinct state-specific SVG icons & px-mode-last-turn renders spinner.svg when working
  const expectedAgentIcons = [
    ["working", "mods/perforce-sidecar/spinner.svg"],
    ["blocked", "mods/perforce-sidecar/lock.svg"],
    ["error", "mods/perforce-sidecar/alert.svg"],
    ["done", "mods/perforce-sidecar/check.svg"],
  ];
  for (const [status, expectedIcon] of expectedAgentIcons) {
    env.setTerminals([{ id: "t1", agent: "claude", status, turn: 3, cwd: "/work/ws-1" }]);
    const tree = panel.render(cx);
    const chip = findNodeById(tree, "px-agent-chip");
    assert.ok(chip, `expected px-agent-chip for status=${status}`);
    assert.ok(
      collectNodeSvgs(chip).includes(expectedIcon),
      `px-agent-chip for status=${status} must render ${expectedIcon}`,
    );
    assert.equal(findAllNodes(chip, (n) => n._roundedFull).length, 0);

    const lastTurnBtn = findNodeById(tree, "px-mode-last-turn");
    assert.equal(
      collectNodeSvgs(lastTurnBtn).includes("mods/perforce-sidecar/spinner.svg"),
      status === "working",
      `px-mode-last-turn must render spinner.svg iff working (status=${status})`,
    );
  }

  // 2) wsPill renders users.svg when hasOverlaps (zero bare dots)
  const treeAll = panel.render(cx);
  const ws1Pill = findNodeById(treeAll, "px-ws-pill-ws-1");
  const ws2Pill = findNodeById(treeAll, "px-ws-pill-ws-2");
  assert.ok(ws1Pill && ws2Pill);
  assert.ok(collectNodeSvgs(ws1Pill).includes("mods/perforce-sidecar/users.svg"), "wsPill with overlaps must render users.svg");
  assert.equal(collectNodeSvgs(ws2Pill).includes("mods/perforce-sidecar/users.svg"), false);
  assert.equal(findAllNodes(ws1Pill, (n) => n._roundedFull).length, 0);

  // 3) renderTurnBar renders spinner.svg for working and lock.svg for blocked (zero bare dots)
  panel.setRecentMode("last-turn", cx);
  await cx.flush();

  const workingTurn = { id: 30, logical_turn: 3, status: "working", is_live: true, file_count: 1, started_at_ms: now - 5_000 };
  panel.recentData = { ...panel.recentData, turn: workingTurn, available_turns: [workingTurn] };
  let turnTree = panel.render(cx);
  let turnBar = findNodeById(turnTree, "px-turn-bar");
  assert.ok(collectNodeSvgs(turnBar).includes("mods/perforce-sidecar/spinner.svg"), "working renderTurnBar must render spinner.svg");
  assert.equal(findAllNodes(turnBar, (n) => n._roundedFull).length, 0);

  const blockedTurn = { id: 30, logical_turn: 3, status: "blocked", is_live: true, file_count: 1, started_at_ms: now - 5_000 };
  panel.recentData = { ...panel.recentData, turn: blockedTurn, available_turns: [blockedTurn] };
  turnTree = panel.render(cx);
  turnBar = findNodeById(turnTree, "px-turn-bar");
  assert.ok(collectNodeSvgs(turnBar).includes("mods/perforce-sidecar/lock.svg"), "blocked renderTurnBar must render lock.svg");
  assert.equal(findAllNodes(turnBar, (n) => n._roundedFull).length, 0);
});

test("GPUI diff.js R1: binary guard, live/blocked/historical(2/5) provenance, nav index -1, boundary guards, reviewed progress, and panel ? p/n alias", async () => {
  const sharedState = new Map();
  let diffRes = { lines: [], added: 0, deleted: 0, is_binary: true, note: null };
  const env = loadDiffModule({
    sharedState,
    spaces: [{ id: "sp-1", active: true, tabs: [{ id: "t1", active: true }] }],
    props: { view: "diff", space: "sp-1", on: null },
    fetchFileDiff: async () => diffRes,
  });
  const cx = makeTestCx();
  const pane = new env.DiffPane();
  pane.init(cx);

  const baseSel = {
    on: null, cwd: "/work/ws-1", workspaceId: "ws-1", workspaceName: "agent-combat",
    client: "dev_combat", cl: "501", clKind: "work",
    depot: "//depot/Game/Tex.uasset", rel: "Game/Tex.uasset", action: "edit",
    fileType: "binary", isOpened: true, haveRev: 2, headRev: 2,
    diffBasis: { mode: "recent", turnId: 30, sinceMs: null, label: "Turn #3", relPath: "Game/Tex.uasset" },
  };

  // 1) Binary file in recent mode renders state card WITHOUT pxd-state-switch-basis
  sharedState.set("perforce-sidecar.selection", { byHost: { "": baseSel } });
  pane.render(cx);
  await cx.flush();
  let tree = pane.render(cx);
  assert.ok(collectNodeText(tree).join(" ").includes("Binary File — No Textual Diff"));
  assert.equal(findNodeById(tree, "pxd-state-switch-basis"), null, "binary state card must NOT render pxd-state-switch-basis");

  // 2) Live working, Blocked awaiting approval, and Historical (2/5) provenance badges
  diffRes = { lines: ["@@ -1,1 +1,2 @@", "+line"], added: 1, deleted: 0, is_binary: false, basis_label: "Turn #5 (turn_start)", have_rev: 2 };
  sharedState.set("perforce-sidecar.selection", {
    byHost: {
      "": {
        ...baseSel,
        depot: "//depot/Game/Combat.cpp", rel: "Game/Combat.cpp", fileType: "text",
        diffBasis: { mode: "recent", turnId: 50, sinceMs: null, label: "Turn #5", relPath: "Game/Combat.cpp" },
        basisMeta: { isHistorical: false, turnStatus: "working", turnPosition: "1/5", baselineSource: "turn_start" },
      },
    },
  });
  pane.render(cx);
  await cx.flush();
  tree = pane.render(cx);
  let liveBadge = findNodeById(tree, "pxd-live-badge");
  assert.ok(liveBadge, "expected pxd-live-badge when turnStatus is working");
  assert.equal(collectNodeText(liveBadge).join(""), "Live · working");
  assert.ok(collectNodeSvgs(liveBadge).includes("mods/perforce-sidecar/spinner.svg"));

  sharedState.set("perforce-sidecar.selection", {
    byHost: {
      "": {
        ...baseSel,
        depot: "//depot/Game/Combat.cpp", rel: "Game/Combat.cpp", fileType: "text",
        diffBasis: { mode: "recent", turnId: 51, sinceMs: null, label: "Turn #5", relPath: "Game/Combat.cpp" },
        basisMeta: { isHistorical: false, turnStatus: "blocked", turnPosition: "1/5", baselineSource: "turn_start" },
      },
    },
  });
  pane.render(cx);
  await cx.flush();
  tree = pane.render(cx);
  liveBadge = findNodeById(tree, "pxd-live-badge");
  assert.ok(liveBadge, "expected pxd-live-badge when turnStatus is blocked");
  assert.equal(collectNodeText(liveBadge).join(""), "Blocked · awaiting approval");
  assert.ok(collectNodeSvgs(liveBadge).includes("mods/perforce-sidecar/lock.svg"));

  sharedState.set("perforce-sidecar.selection", {
    byHost: {
      "": {
        ...baseSel,
        depot: "//depot/Game/Combat.cpp", rel: "Game/Combat.cpp", fileType: "text",
        diffBasis: { mode: "recent", turnId: 40, sinceMs: null, label: "Turn #4", relPath: "Game/Combat.cpp" },
        basisMeta: { isHistorical: true, turnStatus: "done", turnPosition: "2/5", baselineSource: "turn_start" },
      },
    },
  });
  pane.render(cx);
  await cx.flush();
  tree = pane.render(cx);
  assert.equal(findNodeById(tree, "pxd-live-badge"), null);
  assert.equal(
    collectNodeText(findNodeById(tree, "pxd-historical-badge")).join(""),
    "Historical (2/5) · frozen at turn end",
  );

  // 3) nav.index === -1 renders "3 files" (NEVER "File 0/3"!) and reviewedCount/total displays in pxd-reviewed-toggle
  sharedState.set("perforce-sidecar.nav", {
    byHost: {
      "": { index: -1, total: 3, mode: "last-turn", reviewed: false, reviewedCount: 1, canPrev: false, canNext: true },
    },
  });
  tree = pane.render(cx);
  const navTextMinusOne = collectNodeText(findNodeById(tree, "pxd-file-nav")).join(" ");
  assert.ok(navTextMinusOne.includes("3 files"), "nav.index === -1 must render '3 files'");
  assert.equal(navTextMinusOne.includes("File 0/3"), false, "nav.index === -1 must NEVER render 'File 0/3'");
  assert.equal(collectNodeText(findNodeById(tree, "pxd-reviewed-toggle")).join(""), "Mark reviewed (1/3)");

  // 4) Boundary states: index 0 (canPrev: false) & last index (canNext: false)
  sharedState.set("perforce-sidecar.nav", {
    byHost: {
      "": { index: 0, total: 3, mode: "last-turn", reviewed: true, reviewedCount: 1, canPrev: false, canNext: true },
    },
  });
  tree = pane.render(cx);
  assert.equal(collectNodeText(findNodeById(tree, "pxd-reviewed-toggle")).join(""), "Reviewed 1/3");
  assert.equal(findNodeById(tree, "pxd-prev-file")._onClick, null, "disabled pxd-prev-file at index 0 must have no _onClick");
  assert.equal(typeof findNodeById(tree, "pxd-next-file")._onClick, "function");

  const writesBeforeK = env.sharedWrites.filter((w) => w.key === "perforce-sidecar.nav-request").length;
  pane.key({ key: "k" }, cx);
  assert.equal(
    env.sharedWrites.filter((w) => w.key === "perforce-sidecar.nav-request").length,
    writesBeforeK,
    "pressing k when canPrev is false must emit ZERO NAV_REQUEST writes",
  );

  sharedState.set("perforce-sidecar.nav", {
    byHost: {
      "": { index: 2, total: 3, mode: "last-turn", reviewed: false, reviewedCount: 1, canPrev: true, canNext: false },
    },
  });
  tree = pane.render(cx);
  assert.equal(findNodeById(tree, "pxd-next-file")._onClick, null, "disabled pxd-next-file at last index must have no _onClick");
  assert.equal(typeof findNodeById(tree, "pxd-prev-file")._onClick, "function");

  const writesBeforeJ = env.sharedWrites.filter((w) => w.key === "perforce-sidecar.nav-request").length;
  pane.key({ key: "j" }, cx);
  assert.equal(
    env.sharedWrites.filter((w) => w.key === "perforce-sidecar.nav-request").length,
    writesBeforeJ,
    "pressing j when canNext is false must emit ZERO NAV_REQUEST writes",
  );

  // Pressing `v` in All CLs mode emits ZERO NAV_REQUEST writes
  sharedState.set("perforce-sidecar.nav", {
    byHost: {
      "": { index: 0, total: 3, mode: "all", reviewed: false, reviewedCount: 0, canPrev: false, canNext: true },
    },
  });
  const writesBeforeV = env.sharedWrites.filter((w) => w.key === "perforce-sidecar.nav-request").length;
  pane.key({ key: "v" }, cx);
  assert.equal(
    env.sharedWrites.filter((w) => w.key === "perforce-sidecar.nav-request").length,
    writesBeforeV,
    "pressing v in All CLs mode must emit ZERO NAV_REQUEST writes",
  );

  // 5) Static & runtime check: panel.js ? shortcuts overlay includes p / n aliases ("[ / ] · p / n")
  const panelSrc = fs.readFileSync(path.join(MOD_DIR, "panel.js"), "utf8");
  assert.ok(panelSrc.includes('"[ / ] · p / n"'), "panel.js ? shortcuts overlay source must include '[ / ] · p / n'");
  const panelFix = makePanelFixture();
  panelFix.panel.openShortcutsOverlay();
  const helpItems = panelFix.env.overlays.at(-1).props.menu;
  assert.ok(
    helpItems.some((m) => m.shortcut === "[ / ] · p / n"),
    "panel.js openShortcutsOverlay() must expose '[ / ] · p / n' shortcut row",
  );
});

/* -------------------------------------------------------------------------- */
/* 21. Round 3: Cross-Language Provenance Contract & Regression Tests         */
/* -------------------------------------------------------------------------- */

function extractRustBraceBlock(source, signatureRegex, label) {
  const match = signatureRegex.exec(source);
  assert.ok(match, `expected to find Rust ${label}`);
  // Find parameter list closing ')' first, then the function body's opening '{'
  const parenStart = source.indexOf("(", match.index + match[0].length - 1);
  assert.ok(parenStart >= 0, `expected parameter list for Rust ${label}`);
  let parenDepth = 0;
  let parenEnd = -1;
  for (let i = parenStart; i < source.length; i++) {
    if (source[i] === "(") parenDepth++;
    else if (source[i] === ")") {
      parenDepth--;
      if (parenDepth === 0) {
        parenEnd = i;
        break;
      }
    }
  }
  assert.ok(parenEnd > parenStart, `unterminated parameter list for Rust ${label}`);
  const openIdx = source.indexOf("{", parenEnd);
  assert.ok(openIdx >= 0, `expected opening brace for Rust ${label}`);

  let depth = 0;
  let inDouble = false;
  let inLineComment = false;
  let blockCommentDepth = 0;

  for (let i = openIdx; i < source.length; i++) {
    const ch = source[i];
    const next = source[i + 1];

    if (inLineComment) {
      if (ch === "\n") inLineComment = false;
      continue;
    }
    if (blockCommentDepth > 0) {
      if (ch === "/" && next === "*") {
        blockCommentDepth++;
        i++;
      } else if (ch === "*" && next === "/") {
        blockCommentDepth--;
        i++;
      }
      continue;
    }
    if (inDouble) {
      if (ch === "\\") { i++; continue; }
      if (ch === '"') inDouble = false;
      continue;
    }

    if (ch === "/" && next === "/") {
      inLineComment = true;
      i++;
      continue;
    }
    if (ch === "/" && next === "*") {
      blockCommentDepth = 1;
      i++;
      continue;
    }
    if (ch === '"') {
      inDouble = true;
      continue;
    }
    // Skip Rust char literals like '{' or '\'' without mistaking lifetimes ('a, 'static) for strings
    if (ch === "'") {
      if (next === "\\" && source[i + 3] === "'") {
        i += 3;
        continue;
      }
      if (next && next !== "'" && source[i + 2] === "'") {
        i += 2;
        continue;
      }
    }

    if (ch === "{") depth++;
    else if (ch === "}") {
      depth--;
      if (depth === 0) return source.slice(openIdx, i + 1);
    }
  }
  assert.fail(`unterminated brace block for Rust ${label}`);
}

test("Cross-language Rust ↔ JS provenance contract: src/recent/mod.rs & marker.rs baseline sources match Recent.CANONICAL_BASIS_SOURCES 1-to-1", () => {
  const rustSrc = fs.readFileSync(path.resolve(__dirname, "../src/recent/mod.rs"), "utf8");
  const markerSrc = fs.readFileSync(path.resolve(__dirname, "../src/recent/marker.rs"), "utf8");
  const fnTargets = [
    ["resolve_baseline_for_turn_cached", rustSrc, /\bfn\s+resolve_baseline_for_turn_cached\s*\(/],
    ["resolve_baseline_for_since_ms", rustSrc, /\bfn\s+resolve_baseline_for_since_ms\s*\(/],
    ["resolve_p4_have_baseline", rustSrc, /\bfn\s+resolve_p4_have_baseline\s*\(/],
    ["compute_recent_file_diff_full", rustSrc, /\bfn\s+compute_recent_file_diff_full\s*\(/],
    ["baseline_from_marker_baseline_rec", markerSrc, /\bfn\s+baseline_from_marker_baseline_rec\s*\(/],
    ["resolve_marker_file_baseline", markerSrc, /\bfn\s+resolve_marker_file_baseline\s*\(/],
  ];

  const rustSources = new Set();
  for (const [name, src, sig] of fnTargets) {
    const body = extractRustBraceBlock(src, sig, name);
    for (const m of body.matchAll(/\bsource\s*:\s*"([a-z0-9_]+)"\.to_string\(\)/g)) {
      rustSources.add(m[1]);
    }
    for (const m of body.matchAll(/\bbaseline_from_revision\s*\([^)]*,\s*"([a-z0-9_]+)"\s*\)/g)) {
      rustSources.add(m[1]);
    }
  }

  const sortedRust = [...rustSources].sort();
  const sortedJs = [...Recent.CANONICAL_BASIS_SOURCES].sort();

  assert.equal(Object.isFrozen(Recent.CANONICAL_BASIS_SOURCES), true, "CANONICAL_BASIS_SOURCES must be frozen");
  assert.deepEqual(
    sortedRust,
    ["hook_pre", "marker_start", "new_file", "p4_have", "prior_rev", "turn_start"],
    "expected exact 6 canonical baseline sources from src/recent/mod.rs and src/recent/marker.rs",
  );
  assert.deepEqual(
    sortedJs,
    sortedRust,
    "Recent.CANONICAL_BASIS_SOURCES must have exact 1-to-1 set equality with Rust-emitted baseline sources",
  );

  for (const src of sortedRust) {
    const prov = Recent.formatBasisProvenance({
      meta: { basis_label: `Turn #1 (${src})` },
      selBasis: { label: "Turn #1", isHistorical: false },
      isOpened: true,
      showingRecent: true,
    });
    assert.equal(prov.source, src);
    assert.notEqual(prov.tone, "muted", `canonical source ${src} must map to explicit ok/warn provenance`);
  }
});

test("GPUI panel.js R3: switching from last-turn to rolling 15m window clears stale rows immediately and fires zero --since-turn diffs while in flight", async () => {
  const now = Date.now();
  let resolveWindowFetch = null;
  let nextDiffBasisLabel = "Turn #3 (turn_start)";
  const { env, panel, cx, turns, recentByTurn } = makePanelFixture({
    fetchRecent: async (_target, rOpts) => {
      if (rOpts?.window === "15m") {
        return new Promise((resolve) => {
          resolveWindowFetch = resolve;
        });
      }
      return recentByTurn[rOpts?.turnId ?? 30];
    },
    fetchFileDiff: async () => ({
      lines: ["@@ -1,1 +1,2 @@", "+delta"],
      added: 1,
      deleted: 0,
      is_binary: false,
      basis_label: nextDiffBasisLabel,
      have_rev: 2,
    }),
  });

  // Start in last-turn (Turn #3, 2 files)
  panel.setRecentMode("last-turn", cx);
  await cx.flush();
  assert.equal(panel.recentMode, "last-turn");
  assert.equal(panel.recentRows.length, 2);
  assert.equal(panel.selKey, "rf:ws-1\0Game/Combat.cpp");

  const sinceTurnLoadsBefore = env.diffLoads.filter((d) => d.basis?.sinceTurn != null).length;

  // Switch to 15m while fetchRecent is deferred in flight
  panel.setRecentMode("15m", cx);
  assert.equal(panel.recentMode, "15m");
  assert.equal(panel.recentData, null, "stale Turn #3 recentData must be cleared immediately on rolling window switch");
  assert.equal(panel.recentRows.length, 0, "stale Turn #3 rows must be cleared immediately while 15m fetch is in flight");
  assert.equal(panel.selKey, null, "stale Turn #3 file must not remain selected while 15m fetch is in flight");
  assert.equal(
    env.diffLoads.filter((d) => d.basis?.sinceTurn != null).length,
    sinceTurnLoadsBefore,
    "switching to 15m must fire ZERO --since-turn fetchFileDiff calls while in flight",
  );
  assert.equal(typeof resolveWindowFetch, "function", "15m fetchRecent must be in flight");

  // Resolve 15m window response with turn: null, effective_window: "15m", baseline_source: "prior_rev"
  nextDiffBasisLabel = "Since 14:22:00 UTC (prior_rev)";
  resolveWindowFetch({
    turn: null,
    effective_window: "15m",
    available_turns: turns,
    files: [
      {
        workspace_id: "ws-1",
        workspace_name: "agent-combat",
        p4client: "dev_combat",
        depot_path: "//depot/Game/Combat.cpp",
        rel_path: "Game/Combat.cpp",
        action: "edit",
        is_opened: true,
        added: 4,
        deleted: 1,
        modified_at_ms: now - 45_000,
        baseline_source: "prior_rev",
      },
    ],
  });
  await cx.flush();

  assert.equal(
    env.diffLoads.filter((d) => d.basis?.sinceTurn != null).length,
    sinceTurnLoadsBefore,
    "resolving 15m window must still fire ZERO --since-turn fetchFileDiff calls",
  );
  assert.equal(env.diffLoads.at(-1).basis?.sinceTurn, null);
  assert.ok(typeof env.diffLoads.at(-1).basis?.sinceMs === "number");
  assert.equal(panel.recentRows.length, 1);
  assert.equal(panel.selKey, "rf:ws-1\0Game/Combat.cpp");

  const tree = panel.render(cx);
  const provNode = findNodeById(tree, "px-diff-provenance");
  assert.ok(provNode, "expected px-diff-provenance in 15m window");
  assert.equal(collectNodeText(provNode).join(""), "Prior snapshot");
  assert.equal(collectNodeSvgs(provNode).includes("mods/perforce-sidecar/alert.svg"), false);

  const provObj = Recent.formatBasisProvenance({
    meta: panel.diff.meta,
    selBasis: { label: "Last 15m", isHistorical: false, baselineSource: "prior_rev" },
    isOpened: true,
    showingRecent: true,
  });
  assert.equal(provObj.tone, "ok");
  assert.equal(provObj.isFallback, false);
  assert.equal(provObj.shortLabel, "Prior snapshot");
});

test("GPUI panel.js R3: viewing a historical turn preserves the latest turn's file count on px-mode-last-turn", async () => {
  const { panel, cx } = makePanelFixture();

  panel.setRecentMode("last-turn", cx);
  await cx.flush();
  assert.equal(panel.recentData.available_turns[0].file_count, 2);
  let tree = panel.render(cx);
  assert.ok(
    collectNodeText(findNodeById(tree, "px-mode-last-turn")).includes("2"),
    "px-mode-last-turn must display 2 for latest Turn #3",
  );

  // Step to historical Turn #2 (file_count === 1)
  panel.key({ key: "," }, cx);
  await cx.flush();
  assert.equal(panel.recentData.turn.id, 20);
  assert.equal(panel.isViewingHistoricalTurn(), true);
  assert.equal(panel.recentRows.length, 1);

  tree = panel.render(cx);
  const lastTurnPillText = collectNodeText(findNodeById(tree, "px-mode-last-turn"));
  assert.ok(
    lastTurnPillText.includes("2"),
    `px-mode-last-turn must preserve latest turn count (2) while viewing historical Turn #2; got ${JSON.stringify(lastTurnPillText)}`,
  );
  assert.equal(lastTurnPillText.includes("1"), false);
});

test("GPUI panel.js R3: unopened Full File empty copy and opened file loading haveRev provenance", async () => {
  let deferDiff = false;
  let resolveDeferredDiff = null;
  let emptyResponse = false;

  const treeWithRev4 = {
    workspaces: [
      {
        workspace_id: "ws-1", name: "agent-combat", p4client: "dev_combat", role: "worker",
        root_path: "/work/ws-1", opened_total: 1,
        changelists: [
          {
            change: "501", kind: "work", description: "Combat tuning", shelved: false,
            files: [
              {
                depot_path: "//depot/Game/Combat.cpp", rel_path: "Game/Combat.cpp",
                action: "edit", file_type: "text", have_rev: 4, head_rev: 6,
                overlaps: [], added: 6, deleted: 2,
              },
            ],
          },
        ],
      },
    ],
    active_overlaps: [],
    pending_approvals: [],
  };

  const { panel, cx } = makePanelFixture({
    tree: treeWithRev4,
    fetchFileDiff: async () => {
      if (deferDiff) {
        return new Promise((resolve) => {
          resolveDeferredDiff = resolve;
        });
      }
      if (emptyResponse) {
        return { lines: [], added: 0, deleted: 0, is_binary: false, note: null };
      }
      return {
        lines: ["@@ -1,1 +1,2 @@", "+change"],
        added: 1,
        deleted: 0,
        is_binary: false,
        basis_label: "Turn #3 (turn_start)",
        have_rev: 4,
      };
    },
  });

  panel.setRecentMode("last-turn", cx);
  await cx.flush();

  // 1) Unopened file in Full File mode with empty diff shows unopened-local copy
  emptyResponse = true;
  panel.itemClick("rf:ws-1\0Notes/scratch.md", cx);
  await cx.flush();
  panel.setDiffBasis("p4_have", cx);
  await cx.flush();
  assert.equal(panel.diffBasisMode, "p4_have");
  let tree = panel.render(cx);
  const unopenedText = collectNodeText(tree).join(" ");
  assert.ok(
    unopenedText.includes("No content changes recorded for this unopened local file."),
    `expected unopened Full File empty copy, got: ${unopenedText}`,
  );
  assert.equal(unopenedText.includes("against have revision"), false);

  // 2) Opened file (have_rev === 4) switched to P4 Have while loading (diff.meta === null)
  emptyResponse = false;
  panel.itemClick("rf:ws-1\0Game/Combat.cpp", cx);
  await cx.flush();
  assert.equal(panel.getEntry(panel.selKey).f.have_rev, 4);

  deferDiff = true;
  panel.setDiffBasis("p4_have", cx);
  assert.equal(panel.diffBasisMode, "p4_have");
  assert.equal(panel.diff.loading, true);
  assert.equal(panel.diff.meta, null, "diff.meta must be null while P4 Have diff is loading");

  tree = panel.render(cx);
  const provNode = findNodeById(tree, "px-diff-provenance");
  assert.ok(provNode, "expected px-diff-provenance while P4 Have diff is loading");
  assert.equal(
    collectNodeText(provNode).join(""),
    "P4 have #4 → Working copy",
    "loading P4 Have provenance must fall back to sel.f.have_rev === 4",
  );

  // Clean up deferred promise
  deferDiff = false;
  resolveDeferredDiff({ lines: ["@@ -1,1 +1,2 @@", "+done"], added: 1, deleted: 0, is_binary: false, have_rev: 4 });
  await cx.flush();
});

test("GPUI panel.js + diff.js R3: 'Open wide diff pane' context menu syncs selKey, SELECTION, NAV_STATE, and DiffPane j/k/v for both f: and rf:", async () => {
  const sharedState = new Map();
  const { env, panel, cx } = makePanelFixture({ sharedState });

  const diffEnv = loadDiffModule({
    sharedState,
    spaces: [{ id: "sp-1", active: true, machine: null, tabs: [{ id: "t1", active: true }] }],
    props: { view: "diff", space: "sp-1", on: null },
  });
  const diffPane = new diffEnv.DiffPane();
  diffPane.init(cx);

  // --- Part A: All CLs (`f:` row) ---
  // Select first file (Combat.cpp); Audio.cpp (index 1) is unselected
  panel.itemClick("f:ws-1\0//depot/Game/Combat.cpp", cx);
  await cx.flush();
  assert.equal(panel.selKey, "ws-1\0//depot/Game/Combat.cpp");
  assert.equal(sharedState.get("perforce-sidecar.nav").byHost[""].index, 0);

  // Right-click unselected Audio.cpp and activate "Open wide diff pane" via copyMenu()
  panel.itemMenu("f:ws-1\0//depot/Game/Audio.cpp");
  const allMenu = env.overlays.at(-1).props.menu;
  const allOpenIdx = allMenu.findIndex((m) => m.label === "Open wide diff pane");
  assert.ok(allOpenIdx >= 0, "expected 'Open wide diff pane' in f: context menu");

  env.setProps({ menu: allMenu, overlay: "ov-open-f" });
  const allMenuTree = env.copyMenu();
  findNodeById(allMenuTree, `px-menu-${allOpenIdx}`)._onClick({}, cx);

  const actF = sharedState.get("perforce-sidecar.panel-action");
  assert.equal(actF.action, "select-file");
  assert.equal(actF.fk, "ws-1\0//depot/Game/Audio.cpp");

  panel.pollSharedRequests(cx);
  await cx.flush();
  assert.equal(panel.selKey, "ws-1\0//depot/Game/Audio.cpp");
  assert.equal(sharedState.get("perforce-sidecar.selection").byHost[""].depot, "//depot/Game/Audio.cpp");
  assert.deepEqual({ ...sharedState.get("perforce-sidecar.nav").byHost[""] }, {
    index: 1,
    total: 2,
    mode: "all",
    canPrev: true,
    canNext: false,
    reviewed: false,
    reviewedCount: 0,
  });

  // DiffPane reflects File 2/2 and pressing k steps from Audio.cpp -> Combat.cpp
  diffPane.render(cx);
  await cx.flush();
  let diffTree = diffPane.render(cx);
  assert.ok(collectNodeText(findNodeById(diffTree, "pxd-file-nav")).join(" ").includes("File 2/2"));
  diffPane.key({ key: "k" }, cx);
  panel.pollSharedRequests(cx);
  await cx.flush();
  assert.equal(panel.selKey, "ws-1\0//depot/Game/Combat.cpp");

  // --- Part B: Last Turn (`rf:` row) ---
  panel.setRecentMode("last-turn", cx);
  await cx.flush();
  assert.equal(panel.selKey, "rf:ws-1\0Game/Combat.cpp");

  // Right-click unselected second recent file (Notes/scratch.md) and activate "Open wide diff pane"
  panel.itemMenu("rf:ws-1\0Notes/scratch.md");
  const rfMenu = env.overlays.at(-1).props.menu;
  const rfOpenIdx = rfMenu.findIndex((m) => m.label === "Open wide diff pane");
  assert.ok(rfOpenIdx >= 0, "expected 'Open wide diff pane' in rf: context menu");

  env.setProps({ menu: rfMenu, overlay: "ov-open-rf" });
  const rfMenuTree = env.copyMenu();
  findNodeById(rfMenuTree, `px-menu-${rfOpenIdx}`)._onClick({}, cx);

  const actRf = sharedState.get("perforce-sidecar.panel-action");
  assert.equal(actRf.action, "select-file");
  assert.equal(actRf.fk, "rf:ws-1\0Notes/scratch.md");

  panel.pollSharedRequests(cx);
  await cx.flush();
  assert.equal(panel.selKey, "rf:ws-1\0Notes/scratch.md");
  assert.equal(sharedState.get("perforce-sidecar.selection").byHost[""].rel, "Notes/scratch.md");
  assert.equal(sharedState.get("perforce-sidecar.nav").byHost[""].index, 1);
  assert.equal(sharedState.get("perforce-sidecar.nav").byHost[""].total, 2);

  // DiffPane reflects File 2/2; v marks Notes/scratch.md reviewed; k then j steps relative to it
  diffPane.render(cx);
  await cx.flush();
  diffTree = diffPane.render(cx);
  assert.ok(collectNodeText(findNodeById(diffTree, "pxd-file-nav")).join(" ").includes("File 2/2"));

  diffPane.key({ key: "v" }, cx);
  panel.pollSharedRequests(cx);
  assert.equal(panel.isFileReviewed(panel.recentFileBy.get("rf:ws-1\0Notes/scratch.md")), true);
  assert.equal(panel.isFileReviewed(panel.recentFileBy.get("rf:ws-1\0Game/Combat.cpp")), false);

  diffPane.key({ key: "k" }, cx);
  panel.pollSharedRequests(cx);
  await cx.flush();
  assert.equal(panel.selKey, "rf:ws-1\0Game/Combat.cpp");

  diffPane.key({ key: "j" }, cx);
  panel.pollSharedRequests(cx);
  await cx.flush();
  assert.equal(panel.selKey, "rf:ws-1\0Notes/scratch.md");
});

test("GPUI panel.js R3: openAgentPicker() prepends dismissible checkpoint warning when activeAgent is present", async () => {
  const { env, panel, cx } = makePanelFixture();
  assert.ok(panel.activeAgent, "expected activeAgent to be present");
  panel.checkpointError = "px timed out";

  panel.openAgentPicker();
  assert.equal(env.overlays.length, 1);
  const menu = env.overlays[0].props.menu;
  assert.equal(menu[0].header, true);
  assert.equal(menu[0].label, "Checkpoint Warning");
  assert.equal(menu[1].label, "Dismiss checkpoint warning");
  assert.equal(menu[1].sublabel, "px timed out");
  assert.equal(menu[1].action, "dismiss-checkpoint-error");

  env.setProps({ menu, overlay: "ov-agent-warn" });
  const menuTree = env.copyMenu();
  findNodeById(menuTree, "px-menu-1")._onClick({}, cx);

  const act = env.sharedState.get("perforce-sidecar.panel-action");
  assert.equal(act.action, "dismiss-checkpoint-error");

  panel.pollSharedRequests(cx);
  assert.equal(panel.checkpointError, null, "dismiss-checkpoint-error action must clear panel.checkpointError");
});

test("GPUI panel.js R3: per-host reviewedKeys persistence in localStorage, restore on refresh(), and 200-key cap", async () => {
  const storage = new Map();
  const vpsSpace = { id: "sp-vps", active: true, machine: "vps", folder: "/work/ws-1", tabs: [{ id: "t1", active: true }] };
  const localSpace = { id: "sp-local", active: true, machine: null, folder: "/work/ws-1", tabs: [{ id: "t1", active: true }] };

  const { panel, cx } = makePanelFixture({
    storage,
    hostOn: "vps",
    spaceId: "sp-vps",
    spaces: [vpsSpace],
  });

  panel.setRecentMode("last-turn", cx);
  await cx.flush();
  const combatEntry = panel.getEntry("rf:ws-1\0Game/Combat.cpp");
  const expectedKey = panel.reviewKeyForEntry(combatEntry);
  assert.ok(expectedKey);

  // Toggle reviewed via `v` -> persists under px-sidecar-reviewed:vps
  panel.key({ key: "v" }, cx);
  assert.equal(panel.reviewedKeys.has(expectedKey), true);
  const rawStored = storage.get("px-sidecar-reviewed:vps");
  assert.ok(rawStored, "expected reviewedKeys persisted under px-sidecar-reviewed:vps");
  assert.deepEqual(JSON.parse(rawStored), [expectedKey]);
  assert.equal(storage.get("px-sidecar-reviewed:local"), undefined, "vps reviewed keys must not leak to local host key");

  // Fresh Panel instance on the same storage restores reviewedKeys via refresh()
  const freshEnv = loadPanelModule({
    storage,
    spaces: [vpsSpace],
    panes: [{ pane: "p1", tab: "t1", terminal: "vps/t1", cwd: "/work/ws-1" }],
    focused: { space: "sp-vps", pane: "p1", terminal: "vps/t1", cwd: "/work/ws-1" },
    terminals: [{ id: "vps/t1", on: "vps", agent: "claude", status: "done", turn: 3, cwd: "/work/ws-1" }],
    fetchTree: async () => panel.tree,
  });
  const freshCx = makeTestCx();
  freshCx.trackSpawns = false;
  const freshPanel = new freshEnv.Panel();
  freshPanel.init(freshCx);
  freshCx.trackSpawns = true;
  assert.equal(freshPanel.reviewedKeys.size, 0);

  freshPanel.refresh(vpsSpace, freshCx, true);
  await freshCx.flush();
  assert.equal(freshPanel.host, "vps");
  assert.equal(
    freshPanel.reviewedKeys.has(expectedKey),
    true,
    "fresh Panel instance must restore host-scoped reviewedKeys on refresh()",
  );

  // Local host panel on the same storage stays isolated from vps reviewedKeys
  const localEnv = loadPanelModule({
    storage,
    spaces: [localSpace],
    panes: [{ pane: "p1", tab: "t1", terminal: "t1", cwd: "/work/ws-1" }],
    focused: { space: "sp-local", pane: "p1", terminal: "t1", cwd: "/work/ws-1" },
    fetchTree: async () => panel.tree,
  });
  const localCx = makeTestCx();
  localCx.trackSpawns = false;
  const localPanel = new localEnv.Panel();
  localPanel.init(localCx);
  localCx.trackSpawns = true;
  localPanel.refresh(localSpace, localCx, true);
  await localCx.flush();
  assert.equal(localPanel.reviewedKeys.size, 0, "local host must not load vps reviewedKeys");

  // Cap at 200 keys on saveReviewedKeys() and loadReviewedKeys()
  panel.reviewedKeys = new Set();
  for (let i = 0; i < 215; i++) {
    panel.reviewedKeys.add(`turn:30\0ws-1\0File_${i}.cpp`);
  }
  panel.saveReviewedKeys();
  const capped = JSON.parse(storage.get("px-sidecar-reviewed:vps"));
  assert.equal(capped.length, 200, "saveReviewedKeys() must cap persisted entries at 200");
  assert.equal(panel.reviewedKeys.size, 200, "in-memory reviewedKeys must be trimmed to 200");
  assert.equal(capped[0], "turn:30\0ws-1\0File_15.cpp", "oldest keys above 200 must be evicted first");
  assert.equal(capped[199], "turn:30\0ws-1\0File_214.cpp");

  const oversized = Array.from({ length: 225 }, (_, i) => `turn:30\0ws-1\0Seed_${i}.cpp`);
  storage.set("px-sidecar-reviewed:vps", JSON.stringify(oversized));
  freshPanel.loadReviewedKeys();
  assert.equal(freshPanel.reviewedKeys.size, 200, "loadReviewedKeys() must cap restored entries at 200");
  assert.equal(freshPanel.reviewedKeys.has("turn:30\0ws-1\0Seed_0.cpp"), false);
  assert.equal(freshPanel.reviewedKeys.has("turn:30\0ws-1\0Seed_25.cpp"), true);
  assert.equal(freshPanel.reviewedKeys.has("turn:30\0ws-1\0Seed_224.cpp"), true);
});

test("GPUI panel.js R3: keyboard shortcuts T / Shift+t (turn picker), g (agent picker), and arrow aliases in openShortcutsOverlay()", async () => {
  const { env, panel, cx } = makePanelFixture();

  // `T` opens Turn History Picker without toggling recentMode
  assert.equal(panel.recentMode, "all");
  panel.key({ key: "T" }, cx);
  assert.equal(panel.recentMode, "all", "pressing T must not toggle recentMode");
  assert.equal(env.overlays.length, 1);
  assert.match(env.overlays[0].props.menu[0].label, /^Turn History \(/);

  // Shift+`t` also opens Turn History Picker without toggling recentMode
  panel.key({ key: "t", modifiers: { shift: true } }, cx);
  assert.equal(panel.recentMode, "all", "pressing Shift+t must not toggle recentMode");
  assert.equal(env.overlays.length, 2);
  assert.match(env.overlays[1].props.menu[0].label, /^Turn History \(/);

  // `g` opens Agent Picker
  panel.key({ key: "g" }, cx);
  assert.equal(env.overlays.length, 3);
  const agentMenu = env.overlays[2].props.menu;
  assert.ok(agentMenu.some((m) => m.header && m.label === "Active Agent"), "pressing g must open Agent Picker");

  // openShortcutsOverlay() exposes arrow aliases plus T and g
  panel.openShortcutsOverlay();
  const helpMenu = env.overlays.at(-1).props.menu;
  assert.ok(helpMenu.some((m) => m.shortcut === "↑ / ↓ · j / k"), "expected ↑ / ↓ · j / k in shortcuts overlay");
  assert.ok(helpMenu.some((m) => m.shortcut === "← / → · h / l"), "expected ← / → · h / l in shortcuts overlay");
  assert.ok(helpMenu.some((m) => m.shortcut === "T"), "expected T in shortcuts overlay");
  assert.ok(helpMenu.some((m) => m.shortcut === "g"), "expected g in shortcuts overlay");
});

test("Performance: buildSplitRowsFromUnified matches buildSplitRows identically and px.js fetchRecent supports includeDiffs", async () => {
  const sample = [
    "@@ -10,5 +10,6 @@ void UCombat::Fire()",
    "     const float Base = 1.0f;",
    "-    float Dmg = Base * 2.0f;",
    "+    float Dmg = Base * 3.5f;",
    "+    ApplyCrit(Dmg);",
    "     return;",
  ];
  const unified = buildUnifiedRows(sample, "Game/Combat.cpp");
  const fromUnified = buildSplitRowsFromUnified(unified);
  const direct = buildSplitRows(sample, "Game/Combat.cpp");
  assert.deepEqual(fromUnified, direct);

  const calls = [];
  const px = loadPxModule({
    exec: async (cmd, args, opts) => {
      calls.push({ cmd, args: Array.from(args), opts: { ...opts } });
      return { code: 0, stdout: JSON.stringify({ files: [] }), stderr: "" };
    },
  });
  await px.fetchRecent(
    { cwd: "/work/ws-1", on: null },
    { window: "last-turn", includeDiffs: true, diffLimit: 1500 },
  );
  assert.deepEqual(calls[0].args, [
    "recent", "--window", "last-turn", "--include-diffs", "--diff-limit", "1500", "--json",
  ]);
});

test("Performance: panel.js + diff.js consume inline diffs and shared DIFF_CACHE with ZERO duplicate fetchFileDiff calls, and start fetchRecent in parallel with fetchTree", async () => {
  const inlineReport = {
    generated_at: "2027-01-01T08:00:00Z",
    window: "last-turn",
    effective_window: "last-turn",
    fallback_note: null,
    terminal_id: "t1",
    workspace_id: "ws-1",
    workspace_name: "agent-combat",
    turn: {
      id: 30,
      logical_turn: 3,
      terminal_id: "t1",
      agent_name: "claude",
      workspace_id: "ws-1",
      status: "done",
      end_state: "done",
      started_at_ms: 1700000000000,
      ended_at_ms: 1700000010000,
      is_live: false,
      file_count: 2,
    },
    available_turns: [
      { id: 30, logical_turn: 3, terminal_id: "t1", agent_name: "claude", workspace_id: "ws-1", status: "done", is_live: false, file_count: 2 },
    ],
    files: [
      {
        workspace_id: "ws-1",
        workspace_name: "agent-combat",
        p4client: "dev_combat",
        depot_path: "//depot/Game/Combat.cpp",
        rel_path: "Game/Combat.cpp",
        local_path: "/work/ws-1/Game/Combat.cpp",
        action: "edit",
        cl: "501",
        file_type: "text",
        is_opened: true,
        is_binary: false,
        existed_before: true,
        existed_after: true,
        added: 1,
        deleted: 1,
        modified_at_ms: 1700000009000,
        baseline_source: "turn_start",
        diff: {
          lines: ["@@ -1,2 +1,2 @@", "-int dmg = 10;", "+int dmg = 20;", " return dmg;"],
          truncated: false,
          note: null,
          diff_basis: "turn",
          basis_label: "Turn #3 (turn_start)",
        },
      },
      {
        workspace_id: "ws-1",
        workspace_name: "agent-combat",
        p4client: "dev_combat",
        depot_path: "//depot/Game/Dash.cpp",
        rel_path: "Game/Dash.cpp",
        local_path: "/work/ws-1/Game/Dash.cpp",
        action: "edit",
        cl: "501",
        file_type: "text",
        is_opened: true,
        is_binary: false,
        existed_before: true,
        existed_after: true,
        added: 1,
        deleted: 0,
        modified_at_ms: 1700000008000,
        baseline_source: "turn_start",
        diff: {
          lines: ["@@ -1,1 +1,2 @@", " float dash = 1.0f;", "+float bonus = 2.0f;"],
          truncated: false,
          note: null,
          diff_basis: "turn",
          basis_label: "Turn #3 (turn_start)",
        },
      },
    ],
  };

  let resolveTree = null;
  const sharedState = new Map();
  const storage = new Map([["px-sidecar-recent-mode:local", "last-turn"]]);
  const env = loadPanelModule({
    sharedState,
    storage,
    fetchTree: () => new Promise((r) => { resolveTree = r; }),
    fetchRecent: async () => inlineReport,
    fetchFileDiff: async () => {
      throw new Error("should not be called when inline diffs + shared cache hit");
    },
    terminals: [{ id: "t1", agent: "claude", status: "done", turn: 3, cwd: "/work/ws-1" }],
  });
  const diffEnv = loadDiffModule({
    sharedState,
    fetchFileDiff: async () => ({
      lines: ["@@ -1,1 +1,1 @@", "-manual", "+manual"],
      added: 1,
      deleted: 1,
      is_binary: false,
      note: null,
      basis_label: "Turn #3 (turn_start)",
    }),
  });

  const cx = makeTestCx();
  cx.trackSpawns = false;
  const panel = new env.Panel();
  panel.init(cx);
  cx.trackSpawns = true;
  panel.tick(cx, false);
  // Flush microtasks WITHOUT resolving fetchTree yet: fetchRecent must already run and render in parallel!
  await new Promise((r) => setTimeout(r, 0));
  assert.equal(env.recentFetches.length, 1, "last-turn mode must start fetchRecent in parallel without waiting for slow fetchTree");
  assert.equal(env.recentFetches[0].opts.includeDiffs, true, "recent mode must request includeDiffs");
  assert.equal(panel.diff.rows.length > 0, true, "panel must render inline diff immediately with zero fetchFileDiff calls");
  assert.equal(env.diffLoads.length, 0, "panel must make ZERO fetchFileDiff calls when inline diff is present");

  // Wide DiffPane renders the SAME selected file from shared DIFF_CACHE with ZERO fetchFileDiff calls!
  const paneCx = makeTestCx();
  const pane = new diffEnv.DiffPane();
  pane.init(paneCx);
  pane.render(paneCx);
  await paneCx.flush();
  assert.equal(pane.rawLines.length, 4, "DiffPane must populate rawLines synchronously from shared DIFF_CACHE");
  assert.equal(diffEnv.diffLoads.length, 0, "DiffPane must make ZERO duplicate fetchFileDiff calls on shared cache hit");

  // Stepping to file #2 in panel and rendering DiffPane ALSO uses ZERO fetchFileDiff calls!
  panel.command("next", cx);
  await new Promise((r) => setTimeout(r, 0));
  assert.equal(panel.selKey, "rf:ws-1\0Game/Dash.cpp");
  assert.equal(panel.diff.rows.length > 0, true);
  assert.equal(env.diffLoads.length, 0);

  pane.render(paneCx);
  await paneCx.flush();
  assert.equal(pane.rawLines.length, 3);
  assert.equal(diffEnv.diffLoads.length, 0);

  // Manual refresh `r` in DiffPane bypasses shared cache and calls fetchFileDiff
  pane.refresh(paneCx);
  await paneCx.flush();
  assert.equal(diffEnv.diffLoads.length, 1, "manual refresh must bypass cache and fetch fresh diff");

  // Cleanly resolve pending tree promise
  resolveTree({ generated_at: "2027-01-01T08:00:00Z", cached: false, workspaces: [], active_overlaps: [], pending_approvals: [] });
  await cx.flush();
});

test("Performance v4: past-turn CL UI renders before live fetchTree completes, shows CL in Turn Picker/Bar, and skips subprocess on revisiting materialized turns", async () => {
  // 1. px.js supports --cl
  const pxCalls = [];
  const px = loadPxModule({
    exec: async (_cmd, args) => {
      pxCalls.push(Array.from(args));
      return { code: 0, stdout: JSON.stringify({ files: [] }), stderr: "" };
    },
  });
  await px.fetchRecent({ cwd: "/work/ws-1", on: null }, { workspace: "ws-1", cl: "101", includeDiffs: true });
  assert.deepEqual(pxCalls[0], ["recent", "--workspace", "ws-1", "--cl", "101", "--include-diffs", "--json"]);

  // 2. formatTurnPickerItem includes CL #N when cl_number is present
  const item = Recent.formatTurnPickerItem(
    { id: 10, logical_turn: 1, status: "done", file_count: 3, cl_number: "101", agent_name: "claude", terminal_id: "t1" },
    { isCurrent: false, isLatest: false, nowMs: 1_700_000_000_000 },
  );
  assert.equal(item.sublabel, "CL #101 · claude (t1)");

  // 3. Mode strip + Turn Bar + CL pill render even while fetchTree is still pending,
  //    and stepping back/forth to a cached materialized historical turn fires ZERO extra fetchRecent calls!
  const makeMatTurn = (id, num, cl, rel) => ({
    generated_at: "2027-01-01T08:00:00Z",
    window: "last-turn",
    effective_window: "last-turn",
    fallback_note: null,
    terminal_id: "t1",
    workspace_id: "ws-1",
    workspace_name: "agent-combat",
    turn: {
      id,
      logical_turn: num,
      terminal_id: "t1",
      agent_name: "claude",
      workspace_id: "ws-1",
      status: "done",
      started_at_ms: 1700000000000 + id * 1000,
      ended_at_ms: 1700000000500 + id * 1000,
      is_live: false,
      file_count: 1,
      cl_number: cl,
      materialized_at_ms: 1700000099000,
    },
    available_turns: [
      { id: 30, logical_turn: 3, status: "done", is_live: false, file_count: 1, cl_number: "202", materialized_at_ms: 1700000099000 },
      { id: 20, logical_turn: 2, status: "done", is_live: false, file_count: 1, cl_number: "101", materialized_at_ms: 1700000099000 },
    ],
    files: [
      {
        workspace_id: "ws-1",
        workspace_name: "agent-combat",
        p4client: "dev_combat",
        depot_path: `//depot/${rel}`,
        rel_path: rel,
        local_path: `/work/ws-1/${rel}`,
        action: "edit",
        cl,
        file_type: "text",
        is_opened: true,
        is_binary: false,
        existed_before: true,
        existed_after: true,
        added: 1,
        deleted: 0,
        modified_at_ms: 1700000000500 + id * 1000,
        baseline_source: "turn_start",
        diff: {
          lines: ["@@ -1,1 +1,2 @@", " int x = 1;", `+int y = ${num};`],
          truncated: false,
          note: null,
          diff_basis: "turn",
          basis_label: `Turn #${num} (turn_start)`,
        },
      },
    ],
  });
  const byTurn = {
    30: makeMatTurn(30, 3, "202", "Game/Audio.cpp"),
    20: makeMatTurn(20, 2, "101", "Game/Combat.cpp"),
  };

  let resolveTree = null;
  const storage = new Map([["px-sidecar-recent-mode:local", "last-turn"]]);
  const env = loadPanelModule({
    storage,
    fetchTree: () => new Promise((r) => { resolveTree = r; }),
    fetchRecent: async (_t, opts) => byTurn[opts.turnId ?? 30],
    fetchFileDiff: async () => { throw new Error("unexpected fetchFileDiff"); },
    terminals: [{ id: "t1", agent: "claude", status: "done", turn: 3, cwd: "/work/ws-1" }],
  });

  const cx = makeTestCx();
  cx.trackSpawns = false;
  const panel = new env.Panel();
  panel.init(cx);
  cx.trackSpawns = true;
  panel.tick(cx, false);
  await new Promise((r) => setTimeout(r, 0));

  // Even while fetchTree has NOT resolved (panel.loaded === false), Mode Strip, Turn Bar, and CL pill must render!
  assert.equal(panel.loaded, false);
  const treeBeforeLoaded = panel.render(cx);
  assert.ok(findNodeById(treeBeforeLoaded, "px-mode-strip"), "mode strip must render before live fetchTree completes");
  assert.ok(findNodeById(treeBeforeLoaded, "px-turn-bar"), "turn bar must render before live fetchTree completes");
  assert.ok(findNodeById(treeBeforeLoaded, "px-turn-cl"), "turn bar must display CL pill when cl_number is present");

  // Step older to Turn 20 (first visit fetches once and caches materialized snapshot)
  panel.stepTurn(-1, cx);
  await new Promise((r) => setTimeout(r, 0));
  assert.equal(env.recentFetches.length, 2);
  assert.equal(panel.recentData.turn.id, 20);
  assert.equal(panel.diff.rows.length > 0, true);

  // Jump back to Latest (Turn 30), then step older to Turn 20 again -> ZERO extra fetchRecent calls!
  panel.jumpToLatestTurn(cx);
  await new Promise((r) => setTimeout(r, 0));
  const fetchesBeforeRevisit = env.recentFetches.length;
  panel.stepTurn(-1, cx);
  assert.equal(panel.recentData.turn.id, 20);
  assert.equal(panel.diff.rows.length > 0, true);
  assert.equal(env.recentFetches.length, fetchesBeforeRevisit, "revisiting a cached materialized historical turn must fire ZERO fetchRecent calls");
  assert.equal(env.diffLoads.length, 0);

  resolveTree({ generated_at: "2027-01-01T08:00:00Z", cached: false, workspaces: [], active_overlaps: [], pending_approvals: [] });
  await cx.flush();
});

/* -------------------------------------------------------------------------- */
/* 24. Wave 2: Workspace & CL Pre-Filter Scope, Grouping, Cache & Breadcrumbs */
/* -------------------------------------------------------------------------- */

test("recent.js: buildGroupedRecentRows, formatTurnPickerItem delta stats, and formatScopeBreadcrumb", () => {
  // 1. formatTurnPickerItem includes +A/-D when added_total + deleted_total > 0 and omits when 0
  const withDelta = Recent.formatTurnPickerItem(
    {
      id: 42,
      logical_turn: 4,
      status: "done",
      file_count: 3,
      added_total: 42,
      deleted_total: 8,
      cl_number: "100",
      agent_name: "claude",
      terminal_id: "t1",
      ended_at_ms: 1_700_000_000_000 - 30_000,
    },
    { isCurrent: true, isLatest: false, nowMs: 1_700_000_000_000 },
  );
  assert.equal(withDelta.sublabel, "CL #100 · +42/-8 · claude (t1)");

  const zeroDelta = Recent.formatTurnPickerItem(
    { id: 43, logical_turn: 5, status: "done", file_count: 0, added_total: 0, deleted_total: 0, agent_name: "claude" },
    { nowMs: 1_700_000_000_000 },
  );
  assert.equal(zeroDelta.sublabel, "claude");

  // 2. buildGroupedRecentRows: single-CL stays flat (no redundant header clutter)
  const entryA1 = {
    kind: "recent",
    fk: "rf:ws-1\0a.cpp",
    ws: { workspace_id: "ws-1", name: "worker-1" },
    cl: { change: "100", description: "Combat polish" },
    f: { rel_path: "a.cpp", depot_path: "//depot/a.cpp", is_opened: true },
    rf: { workspace_id: "ws-1", workspace_name: "worker-1", rel_path: "a.cpp", cl: "100", is_opened: true, added: 10, deleted: 2 },
  };
  const entryA2 = {
    kind: "recent",
    fk: "rf:ws-1\0b.cpp",
    ws: { workspace_id: "ws-1", name: "worker-1" },
    cl: { change: "100", description: "Combat polish" },
    f: { rel_path: "b.cpp", depot_path: "//depot/b.cpp", is_opened: true },
    rf: { workspace_id: "ws-1", workspace_name: "worker-1", rel_path: "b.cpp", cl: "100", is_opened: true, added: 5, deleted: 1 },
  };
  const single = Recent.buildGroupedRecentRows([entryA1, entryA2]);
  assert.equal(single.rows.length, 2, "single-CL list must stay ungrouped by default");
  assert.ok(single.rows.every((r) => r.kind === "recent"));
  assert.deepEqual(single.sizes, [26, 26]);
  assert.deepEqual(single.fileEntries, [entryA1, entryA2]);

  // alwaysGroup forces a header even for a single group
  const forced = Recent.buildGroupedRecentRows([entryA1], { alwaysGroup: true });
  assert.equal(forced.rows.length, 2);
  assert.equal(forced.rows[0].kind, "recent-group");
  assert.equal(forced.rows[0].cl, "100");
  assert.equal(forced.rows[0].description, "Combat polish");

  // 3. Multi-CL + Unopened grouping aggregates counts/deltas and preserves monotonic fileEntries order
  const entryB1 = {
    kind: "recent",
    fk: "rf:ws-1\0c.cpp",
    ws: { workspace_id: "ws-1", name: "worker-1" },
    cl: { change: "200", description: "" },
    f: { rel_path: "c.cpp", depot_path: "//depot/c.cpp", is_opened: true },
    rf: { workspace_id: "ws-1", workspace_name: "worker-1", rel_path: "c.cpp", cl: "200", is_opened: true, added: 7, deleted: 3 },
  };
  const entryUnopened = {
    kind: "recent",
    fk: "rf:ws-1\0notes.md",
    ws: { workspace_id: "ws-1", name: "worker-1" },
    cl: { change: "", description: "" },
    f: { rel_path: "notes.md", depot_path: null, is_opened: false },
    rf: { workspace_id: "ws-1", workspace_name: "worker-1", rel_path: "notes.md", cl: "", is_opened: false, added: 4, deleted: 0 },
  };
  const grouped = Recent.buildGroupedRecentRows(
    [entryA1, entryB1, entryA2, entryUnopened],
    { clDescriptions: new Map([["ws-1\x00200", "Audio refactor"]]) },
  );
  // 3 group headers + 4 files = 7 display rows
  assert.equal(grouped.rows.length, 7);
  assert.deepEqual(grouped.sizes, [22, 26, 26, 22, 26, 22, 26]);
  assert.equal(grouped.rows[0].kind, "recent-group");
  assert.equal(grouped.rows[0].cl, "100");
  assert.equal(grouped.rows[0].fileCount, 2);
  assert.equal(grouped.rows[0].added, 15);
  assert.equal(grouped.rows[0].deleted, 3);
  assert.equal(grouped.rows[3].kind, "recent-group");
  assert.equal(grouped.rows[3].cl, "200");
  assert.equal(grouped.rows[3].description, "Audio refactor");
  assert.equal(grouped.rows[5].kind, "recent-group");
  assert.equal(grouped.rows[5].cl, "unopened");
  assert.equal(grouped.rows[5].isUnopened, true);
  // fileEntries matches exact top-to-bottom rendered file order (A1, A2, B1, Unopened)
  assert.deepEqual(
    grouped.fileEntries.map((e) => e.fk),
    ["rf:ws-1\0a.cpp", "rf:ws-1\0b.cpp", "rf:ws-1\0c.cpp", "rf:ws-1\0notes.md"],
  );

  // 4. formatScopeBreadcrumb
  assert.equal(
    Recent.formatScopeBreadcrumb({
      workspaceName: "worker-1",
      clFilter: "100",
      turn: { logical_turn: 4 },
      turnPosition: "2/5",
    }),
    "worker-1 · CL #100 · Turn #4 · 2/5",
  );
  assert.equal(
    Recent.formatScopeBreadcrumb({ allWorkspaces: true, clFilter: "default" }),
    "All workspaces · default CL",
  );
  assert.equal(
    Recent.formatScopeBreadcrumb({ clFilter: "unopened", turn: { logical_turn: 2 } }),
    "Unopened · Turn #2",
  );
  assert.equal(Recent.formatScopeBreadcrumb({}), "");
});

test("GPUI panel.js: Recent Scope Strip, #px-turn-cl & group-header toggle, All CLs drill-down, per-host persistence, Esc unwind, and empty recovery", async () => {
  const treeFixture = {
    generated_at: "2027-01-01T08:00:00Z",
    cached: false,
    review_configured: false,
    active_overlaps: [],
    pending_approvals: [],
    workspaces: [
      {
        workspace_id: "ws-1",
        name: "worker-1",
        p4client: "dev_w1",
        role: "worker",
        root_path: "/work/ws-1",
        opened_total: 2,
        changelists: [
          {
            change: "100",
            description: "Combat polish",
            kind: "work",
            files: [{ depot_path: "//depot/Combat.cpp", rel_path: "Combat.cpp", action: "edit", file_type: "text" }],
          },
          {
            change: "200",
            description: "Review handoff",
            kind: "review",
            files: [{ depot_path: "//depot/Audio.cpp", rel_path: "Audio.cpp", action: "edit", file_type: "text" }],
          },
        ],
      },
      {
        workspace_id: "ws-2",
        name: "reviewer-1",
        p4client: "dev_w2",
        role: "reviewer",
        root_path: "/work/ws-2",
        opened_total: 1,
        changelists: [
          {
            change: "300",
            description: "Review CL",
            kind: "review",
            files: [{ depot_path: "//depot/Hud.cpp", rel_path: "Hud.cpp", action: "edit", file_type: "text" }],
          },
        ],
      },
    ],
  };

  const availableCls = [
    { cl: "100", workspace_id: "ws-1", workspace_name: "worker-1", description: "Combat polish", kind: "work", turn_count: 2, file_count: 1, is_unopened: false, last_activity_ms: 1700000010000 },
    { cl: "200", workspace_id: "ws-1", workspace_name: "worker-1", description: "Review handoff", kind: "review", turn_count: 1, file_count: 1, is_unopened: false, last_activity_ms: 1700000009000 },
    { cl: "unopened", workspace_id: "ws-1", workspace_name: "worker-1", description: "", kind: "work", turn_count: 1, file_count: 1, is_unopened: true, last_activity_ms: 1700000008000 },
  ];

  const makeRecent = (rOpts = {}) => {
    const cl = rOpts.cl ?? null;
    if (cl === "999") {
      return {
        generated_at: "2027-01-01T08:00:00Z",
        window: "last-turn",
        effective_window: "last-turn",
        workspace_id: rOpts.workspace ?? "ws-1",
        workspace_name: rOpts.workspace === "ws-2" ? "reviewer-1" : "worker-1",
        cl_filter: "999",
        turn: null,
        available_turns: [],
        available_cls: availableCls,
        files: [],
      };
    }
    const allFiles = [
      {
        workspace_id: "ws-1",
        workspace_name: "worker-1",
        p4client: "dev_w1",
        depot_path: "//depot/Combat.cpp",
        rel_path: "Combat.cpp",
        local_path: "/work/ws-1/Combat.cpp",
        action: "edit",
        cl: "100",
        file_type: "text",
        is_opened: true,
        is_binary: false,
        added: 5,
        deleted: 2,
        modified_at_ms: 1700000010000,
        baseline_source: "turn_start",
        diff: { lines: ["@@ -1,1 +1,2 @@", "+a"], truncated: false, note: null, diff_basis: "turn", basis_label: "Turn #4 (turn_start)" },
      },
      {
        workspace_id: "ws-1",
        workspace_name: "worker-1",
        p4client: "dev_w1",
        depot_path: "//depot/Audio.cpp",
        rel_path: "Audio.cpp",
        local_path: "/work/ws-1/Audio.cpp",
        action: "edit",
        cl: "200",
        file_type: "text",
        is_opened: true,
        is_binary: false,
        added: 3,
        deleted: 1,
        modified_at_ms: 1700000009000,
        baseline_source: "turn_start",
        diff: { lines: ["@@ -1,1 +1,2 @@", "+b"], truncated: false, note: null, diff_basis: "turn", basis_label: "Turn #4 (turn_start)" },
      },
    ];
    const filtered = cl ? allFiles.filter((f) => f.cl === cl) : allFiles;
    return {
      generated_at: "2027-01-01T08:00:00Z",
      window: "last-turn",
      effective_window: "last-turn",
      workspace_id: rOpts.workspace ?? "ws-1",
      workspace_name: rOpts.workspace === "ws-2" ? "reviewer-1" : "worker-1",
      cl_filter: cl,
      turn: {
        id: 40,
        logical_turn: 4,
        terminal_id: rOpts.terminal ?? "t1",
        agent_name: "claude",
        workspace_id: rOpts.workspace ?? "ws-1",
        status: "done",
        is_live: false,
        file_count: filtered.length,
        added_total: 8,
        deleted_total: 3,
        cl_number: cl || "100",
      },
      available_turns: [
        { id: 40, logical_turn: 4, status: "done", is_live: false, file_count: filtered.length, cl_number: cl || "100", added_total: 8, deleted_total: 3 },
      ],
      available_cls: availableCls,
      files: filtered,
    };
  };

  const storage = new Map();
  const env = loadPanelModule({
    storage,
    spaces: [{ id: "sp-1", active: true, folder: "/work/ws-1", tabs: [{ id: "t-1", active: true }] }],
    terminals: [{ id: "t1", agent: "claude", status: "done", turn: 4, cwd: "/work/ws-1" }],
    fetchTree: async () => treeFixture,
    fetchRecent: async (_t, rOpts) => makeRecent(rOpts),
  });
  const cx = makeTestCx();
  cx.trackSpawns = false;
  const panel = new env.Panel();
  panel.init(cx);
  cx.trackSpawns = true;
  panel.tick(cx, false);
  await cx.flush();

  // 1. Contextual drill-down from All CLs: cl: context menu has "Inspect turns for CL #100"
  assert.equal(panel.recentMode, "all");
  panel.itemMenu("cl:ws-1\x00100");
  const clMenu = env.overlays.at(-1).props.menu;
  const inspectClItem = clMenu.find((m) => m.action === "inspect-cl-turns");
  assert.ok(inspectClItem, "cl: context menu must expose inspect-cl-turns");
  assert.equal(inspectClItem.label, "Inspect turns for CL #100");
  assert.deepEqual({ ...inspectClItem.payload }, { workspaceId: "ws-1", cl: "100" });

  // Activate the menu item via copyMenu() -> dispatches PANEL_ACTION -> switches to scoped last-turn
  env.setProps({ menu: clMenu, overlay: "ov-cl" });
  const clMenuTree = env.copyMenu();
  const inspectIdx = clMenu.indexOf(inspectClItem);
  findNodeById(clMenuTree, `px-menu-${inspectIdx}`)._onClick({}, cx);
  panel.pollSharedRequests(cx);
  await cx.flush();

  assert.equal(panel.recentMode, "last-turn");
  assert.equal(panel.recentWsScope, "ws-1");
  assert.equal(panel.recentClFilter, "100");
  assert.equal(env.recentFetches.at(-1).opts.workspace, "ws-1");
  assert.equal(env.recentFetches.at(-1).opts.cl, "100");

  // ws: context menu also exposes "Inspect turns for workspace reviewer-1"
  panel.itemMenu("ws:ws-2");
  const wsMenu = env.overlays.at(-1).props.menu;
  const inspectWsItem = wsMenu.find((m) => m.action === "inspect-ws-turns");
  assert.ok(inspectWsItem, "ws: context menu must expose inspect-ws-turns");
  assert.equal(inspectWsItem.label, "Inspect turns for workspace reviewer-1");

  // 2. Scope strip renders workspace pills, CL pills (with Review accent), and Reset button
  const rendered = panel.render(cx);
  assert.ok(findNodeById(rendered, "px-recent-scope-strip"), "must render #px-recent-scope-strip");
  assert.ok(findNodeById(rendered, "px-recent-ws-auto"));
  assert.ok(findNodeById(rendered, "px-recent-ws-all"));
  assert.ok(findNodeById(rendered, "px-recent-ws-ws-1"));
  assert.ok(findNodeById(rendered, "px-recent-ws-ws-2"));
  assert.ok(findNodeById(rendered, "px-recent-cl-all"));
  assert.ok(findNodeById(rendered, "px-recent-cl-100"));
  const cl200Pill = findNodeById(rendered, "px-recent-cl-200");
  assert.ok(cl200Pill);
  assert.ok(collectNodeText(cl200Pill).join(" ").includes("Review"), "review CL pill must include non-color Review text");
  assert.ok(findNodeById(rendered, "px-recent-cl-unopened"));
  assert.ok(findNodeById(rendered, "px-recent-scope-reset"));

  // Clicking #px-turn-cl clears active CL filter ("100" -> null), and clicking again re-enables it
  findNodeById(rendered, "px-turn-cl")._onClick({}, cx);
  await cx.flush();
  assert.equal(panel.recentClFilter, null, "clicking active #px-turn-cl must clear recentClFilter");
  assert.equal(env.recentFetches.at(-1).opts.cl, undefined);

  // Clicking a CL group header (`rg:ws-1\0200`) filters to CL #200!
  assert.ok(panel.recentDisplayRows.some((r) => r.kind === "recent-group" && r.cl === "200"));
  panel.itemClick("rg:ws-1\x00200", cx);
  await cx.flush();
  assert.equal(panel.recentClFilter, "200", "clicking CL group header must focus recentClFilter on CL #200");
  assert.equal(env.recentFetches.at(-1).opts.cl, "200");

  // 3. Selecting another workspace (ws-2) passes workspace="ws-2" and terminal=null (not focused ws-1 terminal!)
  const r2 = panel.render(cx);
  findNodeById(r2, "px-recent-ws-ws-2")._onClick({}, cx);
  await cx.flush();
  assert.equal(panel.recentWsScope, "ws-2");
  assert.equal(panel.recentClFilter, null, "switching to ws-2 must clear ws-1-only CL #200");
  assert.equal(env.recentFetches.at(-1).opts.workspace, "ws-2");
  assert.equal(env.recentFetches.at(-1).opts.terminal, null, "selecting another workspace must not filter out turns by focused ws-1 terminal");

  // Clicking All WS passes workspace=null, terminal=null
  findNodeById(panel.render(cx), "px-recent-ws-all")._onClick({}, cx);
  await cx.flush();
  assert.equal(panel.recentWsScope, "__all__");
  assert.equal(env.recentFetches.at(-1).opts.workspace, null);
  assert.equal(env.recentFetches.at(-1).opts.terminal, null);

  // 4. Empty-state scope recovery: filter to CL #999 (0 matches) -> shows #px-recent-clear-cl & #px-recent-clear-ws
  panel.setRecentWsScope("ws-1", cx);
  panel.setRecentClFilter("999", cx);
  await cx.flush();
  assert.equal(panel.recentRows.length, 0);
  const emptyTree = panel.render(cx);
  // Active 0-count CL pill is still visible in scope strip so user can see/clear it
  assert.ok(findNodeById(emptyTree, "px-recent-cl-999"), "active 0-count CL filter must still render in scope strip");
  const clearClBtn = findNodeById(emptyTree, "px-recent-clear-cl");
  assert.ok(clearClBtn, "empty state must expose #px-recent-clear-cl");
  assert.ok(findNodeById(emptyTree, "px-recent-clear-ws"), "empty state must expose #px-recent-clear-ws");
  clearClBtn._onClick({}, cx);
  await cx.flush();
  assert.equal(panel.recentClFilter, null, "clicking Clear CL filter must restore unfiltered recent changes");
  assert.equal(panel.recentRows.length, 2);

  // 5. Progressive Esc unwind: 1st Esc closes diff -> 2nd Esc clears recent scope -> 3rd Esc exits to All CLs
  panel.setRecentClFilter("100", cx);
  await cx.flush();
  assert.ok(panel.selKey, "file should be auto-selected");
  panel.key({ key: "escape" }, cx);
  assert.equal(panel.selKey, null, "1st Esc closes inline diff");
  assert.equal(panel.recentMode, "last-turn");
  assert.equal(panel.recentClFilter, "100", "1st Esc preserves active recent scope");

  panel.key({ key: "escape" }, cx);
  await cx.flush();
  assert.equal(panel.recentMode, "last-turn", "2nd Esc stays in last-turn after clearing recent scope");
  assert.equal(panel.recentClFilter, null, "2nd Esc clears recentClFilter");
  assert.equal(panel.recentWsScope, null, "2nd Esc clears recentWsScope");

  panel.key({ key: "escape" }, cx);
  assert.equal(panel.recentMode, "all", "3rd Esc exits recent mode to All CLs");

  // 6. Per-host persistence in localStorage
  panel.setRecentMode("last-turn", cx);
  panel.setRecentWsScope("ws-2", cx);
  panel.setRecentClFilter("300", cx);
  await cx.flush();
  assert.deepEqual(JSON.parse(storage.get("px-sidecar-recent-scope:local")), { ws: "ws-2", cl: "300" });

  // Switch to remote host -> resets scope; switch back to local -> restores ws-2 + CL #300
  env.setSpaces([{ id: "sp-r", active: true, machine: "vps", folder: "/srv/ws", tabs: [{ id: "tr-1", active: true }] }]);
  panel.tick(cx, true);
  await cx.flush();
  assert.equal(panel.host, "vps");
  assert.equal(panel.recentWsScope, null);
  assert.equal(panel.recentClFilter, null);

  env.setSpaces([{ id: "sp-1", active: true, folder: "/work/ws-1", tabs: [{ id: "t-1", active: true }] }]);
  panel.tick(cx, true);
  await cx.flush();
  assert.equal(panel.host, "");
  assert.equal(panel.recentWsScope, "ws-2");
  assert.equal(panel.recentClFilter, "300");
});

test("GPUI panel.js: scope-keyed turnCache isolation, CL-grouped j/k navigation skipping headers, and L/W shortcuts", async () => {
  const makeScopedTurn = (turnId, clFilter) => {
    const isCl100 = clFilter === "100";
    const files = isCl100
      ? [
          {
            workspace_id: "ws-1", workspace_name: "worker-1", p4client: "dev_w1",
            depot_path: "//depot/Cl100Only.cpp", rel_path: "Cl100Only.cpp", local_path: "/work/ws-1/Cl100Only.cpp",
            action: "edit", cl: "100", file_type: "text", is_opened: true, is_binary: false,
            added: 2, deleted: 0, modified_at_ms: 1700000005000, baseline_source: "turn_start",
            diff: { lines: ["@@ -1,1 +1,2 @@", "+cl100"], truncated: false, note: null, diff_basis: "turn", basis_label: "Turn #2 (turn_start)" },
          },
        ]
      : [
          {
            workspace_id: "ws-1", workspace_name: "worker-1", p4client: "dev_w1",
            depot_path: "//depot/A.cpp", rel_path: "A.cpp", local_path: "/work/ws-1/A.cpp",
            action: "edit", cl: "100", file_type: "text", is_opened: true, is_binary: false,
            added: 1, deleted: 0, modified_at_ms: 1700000009000, baseline_source: "turn_start",
            diff: { lines: ["@@ -1,1 +1,2 @@", "+a"], truncated: false, note: null, diff_basis: "turn", basis_label: "Turn #2 (turn_start)" },
          },
          {
            workspace_id: "ws-1", workspace_name: "worker-1", p4client: "dev_w1",
            depot_path: "//depot/B.cpp", rel_path: "B.cpp", local_path: "/work/ws-1/B.cpp",
            action: "edit", cl: "200", file_type: "text", is_opened: true, is_binary: false,
            added: 1, deleted: 0, modified_at_ms: 1700000008000, baseline_source: "turn_start",
            diff: { lines: ["@@ -1,1 +1,2 @@", "+b"], truncated: false, note: null, diff_basis: "turn", basis_label: "Turn #2 (turn_start)" },
          },
        ];
    return {
      generated_at: "2027-01-01T08:00:00Z",
      window: "last-turn",
      effective_window: "last-turn",
      workspace_id: "ws-1",
      workspace_name: "worker-1",
      cl_filter: clFilter ?? null,
      turn: {
        id: turnId,
        logical_turn: turnId === 30 ? 3 : 2,
        terminal_id: "t1",
        agent_name: "claude",
        workspace_id: "ws-1",
        status: "done",
        is_live: false,
        file_count: files.length,
        cl_number: clFilter || "100",
        materialized_at_ms: 1700000099000,
      },
      available_turns: [
        { id: 30, logical_turn: 3, status: "done", is_live: false, file_count: files.length, cl_number: clFilter || "100", materialized_at_ms: 1700000099000 },
        { id: 20, logical_turn: 2, status: "done", is_live: false, file_count: files.length, cl_number: clFilter || "100", materialized_at_ms: 1700000099000 },
      ],
      available_cls: [
        { cl: "100", workspace_id: "ws-1", workspace_name: "worker-1", description: "CL 100", kind: "work", turn_count: 2, file_count: 1, is_unopened: false },
        { cl: "200", workspace_id: "ws-1", workspace_name: "worker-1", description: "CL 200", kind: "work", turn_count: 2, file_count: 1, is_unopened: false },
      ],
      files,
    };
  };

  const storage = new Map([["px-sidecar-recent-mode:local", "last-turn"]]);
  const env = loadPanelModule({
    storage,
    spaces: [{ id: "sp-1", active: true, folder: "/work/ws-1", tabs: [{ id: "t-1", active: true }] }],
    terminals: [{ id: "t1", agent: "claude", status: "done", turn: 3, cwd: "/work/ws-1" }],
    fetchTree: async () => ({
      generated_at: "2027-01-01T08:00:00Z",
      cached: true,
      workspaces: [{ workspace_id: "ws-1", name: "worker-1", p4client: "dev_w1", role: "worker", root_path: "/work/ws-1", opened_total: 2, changelists: [] }],
      active_overlaps: [],
      pending_approvals: [],
    }),
    fetchRecent: async (_t, rOpts) => makeScopedTurn(rOpts.turnId ?? 30, rOpts.cl ?? null),
  });
  const cx = makeTestCx();
  cx.trackSpawns = false;
  const panel = new env.Panel();
  panel.init(cx);
  cx.trackSpawns = true;
  panel.tick(cx, false);
  await cx.flush();

  // 1. Multi-CL list has 2 group headers + 2 files = 4 display rows, while recentRows has 2 files
  assert.equal(panel.recentDisplayRows.length, 4);
  assert.equal(panel.recentRows.length, 2);
  assert.equal(panel.recentDisplayRows[0].kind, "recent-group");
  assert.equal(panel.recentDisplayRows[1].fk, "rf:ws-1\0A.cpp");
  assert.equal(panel.recentDisplayRows[2].kind, "recent-group");
  assert.equal(panel.recentDisplayRows[3].fk, "rf:ws-1\0B.cpp");

  // j/k skips group headers and scrolls to exact display row index (3 for B.cpp, 1 for A.cpp)
  assert.equal(panel.selKey, "rf:ws-1\0A.cpp");
  panel.key({ key: "j" }, cx);
  assert.equal(panel.selKey, "rf:ws-1\0B.cpp");
  assert.equal(panel.recentScroll.scrolledTo.at(-1).idx, 3, "j must scroll to display row index 3 (skipping group header at 2)");
  panel.key({ key: "k" }, cx);
  assert.equal(panel.selKey, "rf:ws-1\0A.cpp");
  assert.equal(panel.recentScroll.scrolledTo.at(-1).idx, 1, "k must scroll to display row index 1 (skipping group header at 0)");

  // 2. Scope-keyed turnCache: cache Turn #20 under unfiltered scope, then switch to CL #100 and step to Turn #20
  panel.stepTurn(-1, cx);
  await cx.flush();
  assert.equal(panel.recentData.turn.id, 20);
  assert.equal(panel.recentRows.length, 2, "unfiltered Turn #20 has 2 files");

  panel.setRecentClFilter("100", cx);
  await cx.flush();
  const fetchesBeforeSteppingCl100 = env.recentFetches.length;
  panel.stepTurn(-1, cx);
  await cx.flush();
  assert.equal(
    env.recentFetches.length,
    fetchesBeforeSteppingCl100 + 1,
    "stepping to Turn #20 under CL #100 MUST NOT hit unfiltered Turn #20 cache",
  );
  assert.equal(panel.recentRows.length, 1);
  assert.equal(panel.recentRows[0].f.rel_path, "Cl100Only.cpp");

  // Revisiting Turn #20 under the SAME CL #100 scope DOES hit cache with 0 extra fetches
  panel.jumpToLatestTurn(cx);
  await cx.flush();
  const fetchesBeforeSameScopeRevisit = env.recentFetches.length;
  panel.stepTurn(-1, cx);
  assert.equal(env.recentFetches.length, fetchesBeforeSameScopeRevisit, "same-scope revisit must hit materialized turnCache");
  assert.equal(panel.recentRows[0].f.rel_path, "Cl100Only.cpp");

  // 3. L opens CL Scope Picker, W cycles workspace scope (Auto -> All WS -> active WS -> Auto), shortcuts overlay documents both
  panel.key({ key: "L" }, cx);
  const clPickerMenu = env.overlays.at(-1).props.menu;
  assert.ok(clPickerMenu.some((m) => m.header && m.label === "CL Scope"), "L must open CL Scope Picker");
  assert.ok(clPickerMenu.some((m) => m.action === "set-recent-cl" && m.payload?.cl === "100"));

  panel.setRecentWsScope(null, cx);
  await cx.flush();
  panel.key({ key: "W" }, cx);
  await cx.flush();
  assert.equal(panel.recentWsScope, "__all__", "1st W switches Auto -> All WS");
  panel.key({ key: "W" }, cx);
  await cx.flush();
  assert.equal(panel.recentWsScope, "ws-1", "2nd W switches All WS -> active WS");
  panel.key({ key: "W" }, cx);
  await cx.flush();
  assert.equal(panel.recentWsScope, null, "3rd W switches active WS -> Auto");

  panel.openShortcutsOverlay();
  const helpMenu = env.overlays.at(-1).props.menu;
  assert.ok(helpMenu.some((m) => m.shortcut === "L"), "shortcuts overlay must document L");
  assert.ok(helpMenu.some((m) => m.shortcut === "W"), "shortcuts overlay must document W");
});

test("GPUI px.js + panel.js + diff.js: fetchTree --workspace & cached bootstrap, live refresh on All CLs, and DiffPane scope badge", async () => {
  // 1. px.js fetchTree supports optional cached & workspace args
  const pxCalls = [];
  const px = loadPxModule({
    exec: async (_cmd, args) => {
      pxCalls.push(Array.from(args));
      return { code: 0, stdout: JSON.stringify({ workspaces: [] }), stderr: "" };
    },
  });
  await px.fetchTree({ cwd: "/work/ws-1", on: null }, true, "ws-1");
  assert.deepEqual(pxCalls[0], ["tree", "--cached", "--workspace", "ws-1", "--json"]);
  await px.fetchTree({ cwd: "/work/ws-1", on: null }, false);
  assert.deepEqual(pxCalls[1], ["tree", "--json"]);

  // 2. Panel bootstraps with cached=true in last-turn mode, switches to live fetchTree(false) on All CLs,
  //    and publishes scopeLabel + clFilter in SELECTION.basisMeta -> rendered as #pxd-scope-badge in DiffPane
  const sharedState = new Map();
  const storage = new Map([
    ["px-sidecar-recent-mode:local", "last-turn"],
    ["px-sidecar-recent-scope:local", JSON.stringify({ ws: "ws-1", cl: "100" })],
  ]);
  const env = loadPanelModule({
    sharedState,
    storage,
    spaces: [{ id: "sp-1", active: true, folder: "/work/ws-1", tabs: [{ id: "t-1", active: true }] }],
    terminals: [{ id: "t1", agent: "claude", status: "done", turn: 4, cwd: "/work/ws-1" }],
    fetchTree: async (_t, cached) => ({
      generated_at: "2027-01-01T08:00:00Z",
      cached: Boolean(cached),
      workspaces: [{ workspace_id: "ws-1", name: "worker-1", p4client: "dev_w1", role: "worker", root_path: "/work/ws-1", opened_total: 1, changelists: [] }],
      active_overlaps: [],
      pending_approvals: [],
    }),
    fetchRecent: async () => ({
      generated_at: "2027-01-01T08:00:00Z",
      window: "last-turn",
      effective_window: "last-turn",
      workspace_id: "ws-1",
      workspace_name: "worker-1",
      cl_filter: "100",
      turn: { id: 40, logical_turn: 4, status: "done", is_live: false, file_count: 1, cl_number: "100" },
      available_turns: [
        { id: 40, logical_turn: 4, status: "done", is_live: false, file_count: 1, cl_number: "100" },
      ],
      available_cls: [
        { cl: "100", workspace_id: "ws-1", workspace_name: "worker-1", description: "Combat", kind: "work", turn_count: 1, file_count: 1, is_unopened: false },
      ],
      files: [
        {
          workspace_id: "ws-1", workspace_name: "worker-1", p4client: "dev_w1",
          depot_path: "//depot/Combat.cpp", rel_path: "Combat.cpp", local_path: "/work/ws-1/Combat.cpp",
          action: "edit", cl: "100", file_type: "text", is_opened: true, is_binary: false,
          added: 1, deleted: 0, modified_at_ms: 1700000009000, baseline_source: "turn_start",
          diff: { lines: ["@@ -1,1 +1,2 @@", " int x = 1;", "+int y = 2;"], truncated: false, note: null, diff_basis: "turn", basis_label: "Turn #4 (turn_start)" },
        },
      ],
    }),
  });
  const diffEnv = loadDiffModule({ sharedState });

  const cx = makeTestCx();
  cx.trackSpawns = false;
  const panel = new env.Panel();
  panel.init(cx);
  cx.trackSpawns = true;
  panel.tick(cx, false);
  await cx.flush();

  assert.equal(env.treeFetches[0].cached, true, "initial last-turn load must bootstrap fetchTree with cached=true");
  const sel = sharedState.get("perforce-sidecar.selection")?.byHost?.[""] ?? null;
  assert.ok(sel, "panel must publish SELECTION");
  assert.equal(sel.basisMeta?.clFilter, "100");
  assert.equal(sel.basisMeta?.scopeLabel, "worker-1 · CL #100 · Turn #4");

  // DiffPane renders #pxd-scope-badge in provenance bar
  const paneCx = makeTestCx();
  const pane = new diffEnv.DiffPane();
  pane.init(paneCx);
  const diffTree = pane.render(paneCx);
  const scopeBadge = findNodeById(diffTree, "pxd-scope-badge");
  assert.ok(scopeBadge, "DiffPane must render #pxd-scope-badge when selection carries scopeLabel");
  assert.equal(collectNodeText(scopeBadge).join(""), "worker-1 · CL #100 · Turn #4");

  // Switching from cached last-turn tree to All CLs triggers a live fetchTree(cached=false)
  panel.setRecentMode("all", cx);
  await cx.flush();
  assert.equal(env.treeFetches.length, 2);
  assert.equal(env.treeFetches[1].cached, false, "switching from cached tree to All CLs must refresh live tree");
});

test("GPUI R1 regression: cached historical turn revisit preserves fresh available_turns and available_cls", async () => {
  let latestPhase = 1;
  const makeResponse = (turnId) => {
    const turns = latestPhase === 1
      ? [
          { id: 20, logical_turn: 2, status: "done", is_live: false, file_count: 1, cl_number: "100", materialized_at_ms: 1700000020000 },
          { id: 10, logical_turn: 1, status: "done", is_live: false, file_count: 1, cl_number: "100", materialized_at_ms: 1700000010000 },
        ]
      : [
          { id: 30, logical_turn: 3, status: "done", is_live: false, file_count: 1, cl_number: "200", materialized_at_ms: 1700000030000 },
          { id: 20, logical_turn: 2, status: "done", is_live: false, file_count: 1, cl_number: "100", materialized_at_ms: 1700000020000 },
          { id: 10, logical_turn: 1, status: "done", is_live: false, file_count: 1, cl_number: "100", materialized_at_ms: 1700000010000 },
        ];
    const cls = latestPhase === 1
      ? [
          { cl: "100", workspace_id: "ws-1", workspace_name: "worker-1", description: "CL 100", kind: "work", turn_count: 2, file_count: 1, is_unopened: false },
        ]
      : [
          { cl: "100", workspace_id: "ws-1", workspace_name: "worker-1", description: "CL 100", kind: "work", turn_count: 2, file_count: 1, is_unopened: false },
          { cl: "200", workspace_id: "ws-1", workspace_name: "worker-1", description: "CL 200", kind: "work", turn_count: 1, file_count: 1, is_unopened: false },
        ];
    const chosenId = turnId ?? turns[0].id;
    const chosenTurn = turns.find((t) => t.id === chosenId) ?? turns[0];
    return {
      generated_at: "2027-01-01T08:00:00Z",
      window: "last-turn",
      effective_window: "last-turn",
      workspace_id: "ws-1",
      workspace_name: "worker-1",
      turn: chosenTurn,
      available_turns: turns,
      available_cls: cls,
      files: [
        {
          workspace_id: "ws-1", workspace_name: "worker-1", p4client: "dev_w1",
          depot_path: `//depot/T${chosenTurn.id}.cpp`, rel_path: `T${chosenTurn.id}.cpp`,
          local_path: `/work/ws-1/T${chosenTurn.id}.cpp`,
          action: "edit", cl: chosenTurn.cl_number, file_type: "text", is_opened: true, is_binary: false,
          added: 1, deleted: 0, modified_at_ms: 1700000009000, baseline_source: "turn_start",
          diff: { lines: ["@@ -1,1 +1,2 @@", `+t${chosenTurn.id}`], truncated: false, note: null, diff_basis: "turn", basis_label: `Turn #${chosenTurn.logical_turn}` },
        },
      ],
    };
  };

  const storage = new Map([["px-sidecar-recent-mode:local", "last-turn"]]);
  const env = loadPanelModule({
    storage,
    spaces: [{ id: "sp-1", active: true, folder: "/work/ws-1", tabs: [{ id: "t-1", active: true }] }],
    terminals: [{ id: "t1", agent: "claude", status: "done", turn: 2, cwd: "/work/ws-1" }],
    fetchTree: async () => ({
      generated_at: "2027-01-01T08:00:00Z",
      cached: true,
      workspaces: [{ workspace_id: "ws-1", name: "worker-1", p4client: "dev_w1", role: "worker", root_path: "/work/ws-1", opened_total: 1, changelists: [] }],
      active_overlaps: [],
      pending_approvals: [],
    }),
    fetchRecent: async (_t, rOpts) => makeResponse(rOpts.turnId ?? null),
  });
  const cx = makeTestCx();
  cx.trackSpawns = false;
  const panel = new env.Panel();
  panel.init(cx);
  cx.trackSpawns = true;
  panel.tick(cx, false);
  await cx.flush();

  // Step back to materialized Turn #10 so it gets cached with phase-1 available_turns ([20, 10]) and available_cls ([100])
  panel.stepTurn(-1, cx);
  await cx.flush();
  assert.equal(panel.recentData.turn.id, 10);
  assert.deepEqual(panel.recentData.available_turns.map((t) => t.id), [20, 10]);
  assert.deepEqual(panel.recentData.available_cls.map((c) => c.cl), ["100"]);

  // Now Turn #30 and CL #200 arrive; jump to latest
  latestPhase = 2;
  panel.jumpToLatestTurn(cx);
  await cx.flush();
  assert.equal(panel.recentData.turn.id, 30);
  assert.deepEqual(panel.recentData.available_turns.map((t) => t.id), [30, 20, 10]);
  assert.deepEqual(panel.recentData.available_cls.map((c) => c.cl), ["100", "200"]);

  // Revisit cached Turn #10 directly: must hit turnCache (0 subprocesses) AND preserve Turn #30 & CL #200!
  const fetchesBefore = env.recentFetches.length;
  panel.selectTurnById(10, cx);
  assert.equal(env.recentFetches.length, fetchesBefore, "revisiting materialized Turn #10 must hit turnCache");
  assert.equal(panel.recentData.turn.id, 10);
  assert.equal(panel.recentRows[0].f.rel_path, "T10.cpp");
  assert.deepEqual(
    panel.recentData.available_turns.map((t) => t.id),
    [30, 20, 10],
    "revisiting cached Turn #10 must NOT overwrite newer Turn #30 in available_turns",
  );
  assert.deepEqual(
    panel.recentData.available_cls.map((c) => c.cl),
    ["100", "200"],
    "revisiting cached Turn #10 must NOT overwrite newer CL #200 in available_cls",
  );
  panel.openTurnPicker();
  const pickerLabels = env.overlays.at(-1).props.menu.map((m) => m.label);
  assert.ok(pickerLabels.some((l) => l.includes("#3")), "Turn Picker must still show newer Turn #3");
});

test("GPUI R1 regression: W and L shortcuts are no-ops in All CLs mode", async () => {
  const storage = new Map();
  const env = loadPanelModule({
    storage,
    spaces: [{ id: "sp-1", active: true, folder: "/work/ws-1", tabs: [{ id: "t-1", active: true }] }],
    fetchTree: async () => ({
      generated_at: "2027-01-01T08:00:00Z",
      cached: false,
      workspaces: [{ workspace_id: "ws-1", name: "worker-1", p4client: "dev_w1", role: "worker", root_path: "/work/ws-1", opened_total: 0, changelists: [] }],
      active_overlaps: [],
      pending_approvals: [],
    }),
  });
  const cx = makeTestCx();
  cx.trackSpawns = false;
  const panel = new env.Panel();
  panel.init(cx);
  cx.trackSpawns = true;
  panel.tick(cx, false);
  await cx.flush();

  assert.equal(panel.recentMode, "all");
  const overlaysBefore = env.overlays.length;
  const recentFetchesBefore = env.recentFetches.length;

  panel.key({ key: "W" }, cx);
  panel.key({ key: "L" }, cx);
  await cx.flush();

  assert.equal(panel.recentWsScope, null, "W must not mutate recentWsScope in All CLs mode");
  assert.equal(panel.recentClFilter, null, "L must not mutate recentClFilter in All CLs mode");
  assert.equal(storage.has("px-sidecar-recent-scope:local"), false, "W/L must not persist scope in All CLs mode");
  assert.equal(env.overlays.length, overlaysBefore, "L must not open CL Scope Picker overlay in All CLs mode");
  assert.equal(env.recentFetches.length, recentFetchesBefore, "W/L must not trigger fetchRecent in All CLs mode");
});

test("GPUI R1 regression: reveal-all-cls triggers live fetchTree(false) when tree is cached", async () => {
  const storage = new Map([["px-sidecar-recent-mode:local", "last-turn"]]);
  const env = loadPanelModule({
    storage,
    spaces: [{ id: "sp-1", active: true, folder: "/work/ws-1", tabs: [{ id: "t-1", active: true }] }],
    terminals: [{ id: "t1", agent: "claude", status: "done", turn: 1, cwd: "/work/ws-1" }],
    fetchTree: async (_t, cached) => ({
      generated_at: "2027-01-01T08:00:00Z",
      cached: Boolean(cached),
      workspaces: [
        {
          workspace_id: "ws-1",
          name: "worker-1",
          p4client: "dev_w1",
          role: "worker",
          root_path: "/work/ws-1",
          opened_total: 1,
          changelists: [
            {
              change: "100",
              description: "Combat",
              files: [
                { depot_path: "//depot/Combat.cpp", rel_path: "Combat.cpp", action: "edit", file_type: "text", have_rev: 2, head_rev: 2 },
              ],
            },
          ],
        },
      ],
      active_overlaps: [],
      pending_approvals: [],
    }),
    fetchRecent: async () => ({
      generated_at: "2027-01-01T08:00:00Z",
      window: "last-turn",
      effective_window: "last-turn",
      workspace_id: "ws-1",
      workspace_name: "worker-1",
      turn: { id: 10, logical_turn: 1, status: "done", is_live: false, file_count: 1, cl_number: "100" },
      available_turns: [{ id: 10, logical_turn: 1, status: "done", is_live: false, file_count: 1, cl_number: "100" }],
      available_cls: [{ cl: "100", workspace_id: "ws-1", workspace_name: "worker-1", description: "Combat", kind: "work", turn_count: 1, file_count: 1, is_unopened: false }],
      files: [
        {
          workspace_id: "ws-1", workspace_name: "worker-1", p4client: "dev_w1",
          depot_path: "//depot/Combat.cpp", rel_path: "Combat.cpp", local_path: "/work/ws-1/Combat.cpp",
          action: "edit", cl: "100", file_type: "text", is_opened: true, is_binary: false,
          added: 1, deleted: 0, modified_at_ms: 1700000009000, baseline_source: "turn_start",
          diff: { lines: ["@@ -1,1 +1,2 @@", "+x"], truncated: false, note: null, diff_basis: "turn", basis_label: "Turn #1" },
        },
      ],
    }),
  });
  const cx = makeTestCx();
  cx.trackSpawns = false;
  const panel = new env.Panel();
  panel.init(cx);
  cx.trackSpawns = true;
  panel.tick(cx, false);
  await cx.flush();

  assert.equal(env.treeFetches.length, 1);
  assert.equal(env.treeFetches[0].cached, true);
  assert.equal(panel.tree.cached, true);

  panel.applyPanelAction({ action: "reveal-all-cls", fk: "ws-1\0//depot/Combat.cpp" }, cx);
  await cx.flush();

  assert.equal(panel.recentMode, "all");
  assert.equal(panel.selKey, "ws-1\0//depot/Combat.cpp");
  assert.equal(env.treeFetches.length, 2, "reveal-all-cls must trigger a live fetchTree when tree.cached is true");
  assert.equal(env.treeFetches[1].cached, false, "reveal-all-cls live refresh must pass cached=false");
  assert.equal(panel.tree.cached, false, "live refresh must clear tree.cached even when tree sig is unchanged");
});

test("GPUI R1 regression: switching recentClFilter immediately clears stale rows while keeping CL pills intact", async () => {
  let resolvePendingFetch = null;
  let holdNextFetch = false;
  const storage = new Map([["px-sidecar-recent-mode:local", "last-turn"]]);
  const env = loadPanelModule({
    storage,
    spaces: [{ id: "sp-1", active: true, folder: "/work/ws-1", tabs: [{ id: "t-1", active: true }] }],
    terminals: [{ id: "t1", agent: "claude", status: "done", turn: 2, cwd: "/work/ws-1" }],
    fetchTree: async () => ({
      generated_at: "2027-01-01T08:00:00Z",
      cached: true,
      workspaces: [{ workspace_id: "ws-1", name: "worker-1", p4client: "dev_w1", role: "worker", root_path: "/work/ws-1", opened_total: 2, changelists: [] }],
      active_overlaps: [],
      pending_approvals: [],
    }),
    fetchRecent: async (_t, rOpts) => {
      const payload = {
        generated_at: "2027-01-01T08:00:00Z",
        window: "last-turn",
        effective_window: "last-turn",
        workspace_id: "ws-1",
        workspace_name: "worker-1",
        cl_filter: rOpts.cl ?? null,
        turn: { id: 20, logical_turn: 2, status: "done", is_live: false, file_count: 1, cl_number: rOpts.cl ?? "100" },
        available_turns: [{ id: 20, logical_turn: 2, status: "done", is_live: false, file_count: 1, cl_number: rOpts.cl ?? "100" }],
        available_cls: [
          { cl: "100", workspace_id: "ws-1", workspace_name: "worker-1", description: "CL 100", kind: "work", turn_count: 1, file_count: 1, is_unopened: false },
          { cl: "200", workspace_id: "ws-1", workspace_name: "worker-1", description: "CL 200", kind: "work", turn_count: 1, file_count: 1, is_unopened: false },
        ],
        files: [
          {
            workspace_id: "ws-1", workspace_name: "worker-1", p4client: "dev_w1",
            depot_path: rOpts.cl === "200" ? "//depot/Cl200.cpp" : "//depot/Cl100.cpp",
            rel_path: rOpts.cl === "200" ? "Cl200.cpp" : "Cl100.cpp",
            local_path: rOpts.cl === "200" ? "/work/ws-1/Cl200.cpp" : "/work/ws-1/Cl100.cpp",
            action: "edit", cl: rOpts.cl === "200" ? "200" : "100", file_type: "text", is_opened: true, is_binary: false,
            added: 1, deleted: 0, modified_at_ms: 1700000009000, baseline_source: "turn_start",
            diff: { lines: ["@@ -1,1 +1,2 @@", "+x"], truncated: false, note: null, diff_basis: "turn", basis_label: "Turn #2" },
          },
        ],
      };
      if (holdNextFetch) {
        holdNextFetch = false;
        return new Promise((resolve) => {
          resolvePendingFetch = () => resolve(payload);
        });
      }
      return payload;
    },
  });
  const cx = makeTestCx();
  cx.trackSpawns = false;
  const panel = new env.Panel();
  panel.init(cx);
  cx.trackSpawns = true;
  panel.tick(cx, false);
  await cx.flush();

  assert.equal(panel.recentRows.length, 1);
  assert.equal(panel.recentRows[0].f.rel_path, "Cl100.cpp");
  assert.equal(panel.selKey, "rf:ws-1\0Cl100.cpp");

  // Hold the fetchRecent promise so we can inspect synchronous in-flight state right after switching CL filter
  holdNextFetch = true;
  panel.setRecentClFilter("200", cx);

  assert.equal(panel.recentRows.length, 0, "stale prior-CL recentRows must be cleared immediately while fetch is in flight");
  assert.equal(panel.recentDisplayRows.length, 0, "stale prior-CL recentDisplayRows must be cleared immediately while fetch is in flight");
  assert.equal(panel.recentDisplaySizes.length, 0, "stale recentDisplaySizes must be cleared immediately");
  assert.equal(panel.selKey, null, "stale prior-CL selection must be cleared immediately");
  assert.deepEqual(
    panel.recentData.available_cls.map((c) => c.cl),
    ["100", "200"],
    "CL pills in available_cls must remain intact (no flicker) while switching CL filter",
  );
  const inFlightTree = panel.render(cx);
  assert.ok(findNodeById(inFlightTree, "px-recent-cl-100"), "CL #100 pill stays rendered while switching CL filter");
  assert.ok(findNodeById(inFlightTree, "px-recent-cl-200"), "CL #200 pill stays rendered while switching CL filter");
  const inFlightText = collectNodeText(inFlightTree).join(" ");
  assert.match(inFlightText, /Loading recent changes/, "in-flight CL scope switch must display loading state, not empty-state flash");
  assert.equal(findNodeById(inFlightTree, "px-recent-clear-cl"), null, "in-flight loading state must not flash empty recovery CTA");

  // Complete the in-flight fetch -> CL #200 file renders cleanly
  resolvePendingFetch();
  await cx.flush();
  assert.equal(panel.recentRows.length, 1);
  assert.equal(panel.recentRows[0].f.rel_path, "Cl200.cpp");
  assert.equal(panel.selKey, "rf:ws-1\0Cl200.cpp");
});

test("GPUI R1 regression: seedInlineDiffCache batches 15 inline diffs into 1 DIFF_CACHE write and preserves selected + top entries", async () => {
  const px = loadPxModule();
  assert.equal(px.linesEqual(["a", "b"], ["a", "b"]), true);
  assert.equal(px.linesEqual(["a", "b"], ["a", "c"]), false);
  assert.equal(px.linesEqual(["a"], null), false);
  assert.equal(
    px.makeDiffCacheKey("", "ws-1", "//depot/F.cpp", "F.cpp", null, { sinceTurn: 5 }),
    "|ws-1|//depot/F.cpp|F.cpp||turn:5",
  );

  const files = Array.from({ length: 15 }, (_, i) => ({
    workspace_id: "ws-1",
    workspace_name: "worker-1",
    p4client: "dev_w1",
    depot_path: `//depot/File${String(i).padStart(2, "0")}.cpp`,
    rel_path: `File${String(i).padStart(2, "0")}.cpp`,
    local_path: `/work/ws-1/File${String(i).padStart(2, "0")}.cpp`,
    action: "edit",
    cl: "100",
    file_type: "text",
    is_opened: true,
    is_binary: false,
    added: 1,
    deleted: 0,
    modified_at_ms: 1700000099000 - i * 1000,
    baseline_source: "turn_start",
    diff: {
      lines: ["@@ -1,1 +1,2 @@", `+line_${i}`],
      truncated: false,
      note: null,
      diff_basis: "turn",
      basis_label: "Turn #5 (turn_start)",
    },
  }));

  const storage = new Map([["px-sidecar-recent-mode:local", "last-turn"]]);
  const env = loadPanelModule({
    storage,
    spaces: [{ id: "sp-1", active: true, folder: "/work/ws-1", tabs: [{ id: "t-1", active: true }] }],
    terminals: [{ id: "t1", agent: "claude", status: "done", turn: 5, cwd: "/work/ws-1" }],
    fetchTree: async () => ({
      generated_at: "2027-01-01T08:00:00Z",
      cached: true,
      workspaces: [{ workspace_id: "ws-1", name: "worker-1", p4client: "dev_w1", role: "worker", root_path: "/work/ws-1", opened_total: 15, changelists: [] }],
      active_overlaps: [],
      pending_approvals: [],
    }),
    fetchRecent: async () => ({
      generated_at: "2027-01-01T08:00:00Z",
      window: "last-turn",
      effective_window: "last-turn",
      workspace_id: "ws-1",
      workspace_name: "worker-1",
      turn: { id: 50, logical_turn: 5, status: "done", is_live: false, file_count: 15, cl_number: "100" },
      available_turns: [{ id: 50, logical_turn: 5, status: "done", is_live: false, file_count: 15, cl_number: "100" }],
      available_cls: [{ cl: "100", workspace_id: "ws-1", workspace_name: "worker-1", description: "Batch", kind: "work", turn_count: 1, file_count: 15, is_unopened: false }],
      files,
    }),
  });

  const cx = makeTestCx();
  cx.trackSpawns = false;
  const panel = new env.Panel();
  panel.init(cx);
  cx.trackSpawns = true;
  panel.tick(cx, false);
  await cx.flush();

  // Verify seedInlineDiffCache itself writes DIFF_CACHE in a single batched setShared call
  // and prioritizes selected tail file (#14) + top files (#00..#10), never evicting them for #11..#13!
  panel.selKey = "rf:ws-1\0File14.cpp";
  const cacheWritesBefore = env.sharedWrites.filter((w) => w.key === "perforce-sidecar.diff-cache").length;
  panel.seedInlineDiffCache();
  const cacheWritesAfter = env.sharedWrites.filter((w) => w.key === "perforce-sidecar.diff-cache").length;

  assert.equal(
    cacheWritesAfter - cacheWritesBefore,
    1,
    "seedInlineDiffCache must publish all entries in ONE batched setShared(DIFF_CACHE) write",
  );

  const cachedEntries = env.sharedState.get("perforce-sidecar.diff-cache")?.entries ?? {};
  const keys = Object.keys(cachedEntries);
  assert.equal(keys.length, 12, "DIFF_CACHE must cap at DIFF_CACHE_MAX (12) entries");

  const keyFor = (i) =>
    px.makeDiffCacheKey(
      "",
      "ws-1",
      `//depot/File${String(i).padStart(2, "0")}.cpp`,
      `File${String(i).padStart(2, "0")}.cpp`,
      null,
      { sinceTurn: 50, relPath: `File${String(i).padStart(2, "0")}.cpp` },
    );

  assert.ok(cachedEntries[keyFor(14)], "selected file File14.cpp must be retained first in DIFF_CACHE");
  for (let i = 0; i <= 10; i++) {
    assert.ok(cachedEntries[keyFor(i)], `top file File${String(i).padStart(2, "0")}.cpp must be retained in DIFF_CACHE`);
  }
  assert.equal(cachedEntries[keyFor(11)], undefined, "tail file File11.cpp must not evict selected/top entries");
  assert.equal(cachedEntries[keyFor(12)], undefined, "tail file File12.cpp must not evict selected/top entries");
  assert.equal(cachedEntries[keyFor(13)], undefined, "tail file File13.cpp must not evict selected/top entries");
});

/* -------------------------------------------------------------------------- */
/* Round 3 Fresh-Eyes Regressions (recent.js + panel.js)                      */
/* -------------------------------------------------------------------------- */

test("recent.js R3: mergeRecentClFacets and shouldClearClForWorkspace pure helpers", () => {
  const workspaces = [
    {
      workspace_id: "ws-1",
      name: "worker-1",
      role: "worker",
      changelists: [
        { change: "100", description: "Combat tuning", kind: "work" },
        { change: "200", description: "[review] Audio polish" },
      ],
    },
    {
      workspace_id: "ws-2",
      name: "reviewer-1",
      role: "reviewer",
      changelists: [
        { change: "300", description: "Review handoff" },
      ],
    },
  ];
  const wsByMap = new Map(workspaces.map((w) => [w.workspace_id, w]));

  // 1) shouldClearClForWorkspace
  assert.equal(Recent.shouldClearClForWorkspace(null, "ws-1", [], wsByMap), false);
  assert.equal(Recent.shouldClearClForWorkspace("default", "ws-1", [], wsByMap), false);
  assert.equal(Recent.shouldClearClForWorkspace("unopened", "ws-1", [], wsByMap), false);
  assert.equal(Recent.shouldClearClForWorkspace("300", null, [], wsByMap), false);
  assert.equal(Recent.shouldClearClForWorkspace("300", "__all__", [], wsByMap), false);

  // Owned via wsByMap -> keep
  assert.equal(Recent.shouldClearClForWorkspace("100", "ws-1", [], wsByMap), false);
  // Owned via availableCls (even if not in wsByMap) -> keep
  assert.equal(
    Recent.shouldClearClForWorkspace("555", "ws-1", [{ cl: "555", workspace_id: "ws-1" }], new Map()),
    false,
  );
  // Owned by ws-2, switching to ws-1 (present in wsByMap) -> clear
  assert.equal(
    Recent.shouldClearClForWorkspace("300", "ws-1", [{ cl: "300", workspace_id: "ws-2" }], wsByMap),
    true,
  );
  // Owned by ws-2 in availableCls when wsByMap is empty -> clear
  assert.equal(
    Recent.shouldClearClForWorkspace("300", "ws-1", [{ cl: "300", workspace_id: "ws-2" }], new Map()),
    true,
  );
  // No workspace data in either availableCls or wsByMap -> do not blindly clear
  assert.equal(Recent.shouldClearClForWorkspace("300", "ws-1", [], new Map()), false);

  // 2) mergeRecentClFacets: merges duplicate CLs across workspaces, enriches from tree, sorts opened before unopened
  //    and by last_activity_ms descending, and synthesizes 0-count activeClFilter when missing
  const merged = Recent.mergeRecentClFacets({
    availableCls: [
      { cl: "unopened", workspace_id: "ws-1", turn_count: 1, file_count: 2, is_unopened: true, last_activity_ms: 9000 },
      { cl: "100", workspace_id: "ws-1", turn_count: 2, file_count: 3, last_activity_ms: 4000 },
      { cl: "200", workspace_id: "ws-1", turn_count: 1, file_count: 1, last_activity_ms: 2000 },
      { cl: "200", workspace_id: "ws-2", workspace_name: "reviewer-1", kind: "review", turn_count: 3, file_count: 4, last_activity_ms: 7000 },
    ],
    workspaces,
    wsFilterId: "ws-2",
    activeClFilter: "300",
  });

  assert.deepEqual(merged.map((f) => f.cl), ["200", "100", "300", "unopened"]);

  const f200 = merged.find((f) => f.cl === "200");
  assert.equal(f200.turn_count, 4);
  assert.equal(f200.file_count, 5);
  assert.equal(f200.kind, "review");
  assert.equal(f200.description, "[review] Audio polish");
  assert.deepEqual(f200.workspace_names, ["worker-1", "reviewer-1"]);
  assert.equal(f200.last_activity_ms, 7000);

  const f100 = merged.find((f) => f.cl === "100");
  assert.equal(f100.description, "Combat tuning");
  assert.equal(f100.workspace_name, "worker-1");
  assert.equal(f100.kind, "work");

  const f300 = merged.find((f) => f.cl === "300");
  assert.equal(f300.turn_count, 0);
  assert.equal(f300.file_count, 0);
  assert.equal(f300.workspace_id, "ws-2");
  assert.equal(f300.workspace_name, "reviewer-1");
  assert.equal(f300.description, "Review handoff");
  assert.equal(f300.kind, "review");
});

test("GPUI panel.js R3: switching from rolling 15m -> last-turn clears stale rolling rows and renders loading state while in-flight", async () => {
  let holdLastTurn = false;
  let resolveLastTurn = null;
  const storage = new Map([["px-sidecar-recent-mode:local", "15m"]]);
  const env = loadPanelModule({
    storage,
    spaces: [{ id: "sp-1", active: true, folder: "/work/ws-1", tabs: [{ id: "t-1", active: true }] }],
    terminals: [{ id: "t1", agent: "claude", status: "done", turn: 2, cwd: "/work/ws-1" }],
    fetchTree: async () => ({
      generated_at: "2027-01-01T08:00:00Z",
      cached: true,
      workspaces: [{ workspace_id: "ws-1", name: "worker-1", p4client: "dev_w1", role: "worker", root_path: "/work/ws-1", opened_total: 2, changelists: [] }],
      active_overlaps: [],
      pending_approvals: [],
    }),
    fetchRecent: async (_t, rOpts) => {
      if (rOpts.window === "15m") {
        return {
          generated_at: "2027-01-01T08:00:00Z",
          window: "15m",
          effective_window: "15m",
          workspace_id: "ws-1",
          workspace_name: "worker-1",
          turn: null,
          available_turns: [],
          available_cls: [
            { cl: "100", workspace_id: "ws-1", workspace_name: "worker-1", description: "CL 100", kind: "work", turn_count: 1, file_count: 1, is_unopened: false },
          ],
          files: [
            {
              workspace_id: "ws-1", workspace_name: "worker-1", p4client: "dev_w1",
              depot_path: "//depot/RollingOnly.cpp", rel_path: "RollingOnly.cpp", local_path: "/work/ws-1/RollingOnly.cpp",
              action: "edit", cl: "100", file_type: "text", is_opened: true, is_binary: false,
              added: 3, deleted: 1, modified_at_ms: 1700000009000, baseline_source: "prior_rev",
              diff: { lines: ["@@ -1,1 +1,2 @@", "+rolling"], truncated: false, note: null, diff_basis: "window", basis_label: "Last 15m" },
            },
          ],
        };
      }
      const turnPayload = {
        generated_at: "2027-01-01T08:00:05Z",
        window: "last-turn",
        effective_window: "last-turn",
        workspace_id: "ws-1",
        workspace_name: "worker-1",
        turn: { id: 20, logical_turn: 2, status: "done", is_live: false, file_count: 1, cl_number: "100" },
        available_turns: [{ id: 20, logical_turn: 2, status: "done", is_live: false, file_count: 1, cl_number: "100" }],
        available_cls: [
          { cl: "100", workspace_id: "ws-1", workspace_name: "worker-1", description: "CL 100", kind: "work", turn_count: 1, file_count: 1, is_unopened: false },
        ],
        files: [
          {
            workspace_id: "ws-1", workspace_name: "worker-1", p4client: "dev_w1",
            depot_path: "//depot/TurnOnly.cpp", rel_path: "TurnOnly.cpp", local_path: "/work/ws-1/TurnOnly.cpp",
            action: "edit", cl: "100", file_type: "text", is_opened: true, is_binary: false,
            added: 2, deleted: 0, modified_at_ms: 1700000010000, baseline_source: "turn_start",
            diff: { lines: ["@@ -1,1 +1,2 @@", "+turn"], truncated: false, note: null, diff_basis: "turn", basis_label: "Turn #2" },
          },
        ],
      };
      if (holdLastTurn) {
        holdLastTurn = false;
        return new Promise((resolve) => {
          resolveLastTurn = () => resolve(turnPayload);
        });
      }
      return turnPayload;
    },
  });

  const cx = makeTestCx();
  cx.trackSpawns = false;
  const panel = new env.Panel();
  panel.init(cx);
  cx.trackSpawns = true;
  panel.tick(cx, false);
  await cx.flush();

  assert.equal(panel.recentMode, "15m");
  assert.equal(panel.recentRows.length, 1);
  assert.equal(panel.recentRows[0].f.rel_path, "RollingOnly.cpp");
  assert.equal(panel.selKey, "rf:ws-1\0RollingOnly.cpp");

  // Switch 15m -> last-turn while holding the fetchRecent response
  holdLastTurn = true;
  panel.setRecentMode("last-turn", cx);

  assert.equal(panel.recentMode, "last-turn");
  assert.equal(panel.recentRows.length, 0, "stale rolling rows must be cleared immediately on 15m -> last-turn");
  assert.equal(panel.recentDisplayRows.length, 0, "stale rolling display rows must be cleared immediately");
  assert.equal(panel.selKey, null, "stale rolling selection must be cleared immediately");
  assert.equal(panel.recentData?._switchingScope, true, "must mark _switchingScope while in-flight");
  assert.deepEqual(
    panel.recentData.available_cls.map((c) => c.cl),
    ["100"],
    "available_cls pills must be preserved while switching rolling -> last-turn",
  );
  const inFlightTree = panel.render(cx);
  const inFlightText = collectNodeText(inFlightTree).join(" ");
  assert.match(inFlightText, /Loading recent changes…/, "must render Loading recent changes… while in-flight");
  assert.equal(inFlightText.includes("RollingOnly.cpp"), false, "must not flash stale rolling file while in-flight");

  resolveLastTurn();
  await cx.flush();
  assert.equal(panel.recentRows.length, 1);
  assert.equal(panel.recentRows[0].f.rel_path, "TurnOnly.cpp");
  assert.equal(panel.selKey, "rf:ws-1\0TurnOnly.cpp");
});

test("GPUI panel.js R3: switching WS scope to Auto clears incompatible numbered CL while keeping default, unopened, or active-WS CL", async () => {
  const storage = new Map([["px-sidecar-recent-mode:local", "last-turn"]]);
  const env = loadPanelModule({
    storage,
    spaces: [{ id: "sp-1", active: true, folder: "/work/ws-1", tabs: [{ id: "t-1", active: true }] }],
    terminals: [{ id: "t1", agent: "claude", status: "done", turn: 2, cwd: "/work/ws-1" }],
    fetchTree: async () => ({
      generated_at: "2027-01-01T08:00:00Z",
      cached: false,
      workspaces: [
        {
          workspace_id: "ws-1", name: "worker-1", p4client: "dev_w1", role: "worker", root_path: "/work/ws-1",
          opened_total: 1,
          changelists: [{ change: "100", description: "WS1 CL", files: [] }],
        },
        {
          workspace_id: "ws-2", name: "reviewer-1", p4client: "dev_r1", role: "reviewer", root_path: "/work/ws-2",
          opened_total: 1,
          changelists: [{ change: "300", description: "WS2 CL", files: [] }],
        },
      ],
      active_overlaps: [],
      pending_approvals: [],
    }),
    fetchRecent: async (_t, rOpts) => ({
      generated_at: "2027-01-01T08:00:00Z",
      window: "last-turn",
      effective_window: "last-turn",
      workspace_id: rOpts.workspace ?? "ws-1",
      workspace_name: rOpts.workspace === "ws-2" ? "reviewer-1" : "worker-1",
      turn: { id: 10, logical_turn: 1, status: "done", is_live: false, file_count: 0 },
      available_turns: [{ id: 10, logical_turn: 1, status: "done", is_live: false, file_count: 0 }],
      available_cls: rOpts.workspace === "ws-2"
        ? [{ cl: "300", workspace_id: "ws-2", workspace_name: "reviewer-1", description: "WS2 CL", kind: "review", turn_count: 1, file_count: 1, is_unopened: false }]
        : [{ cl: "100", workspace_id: "ws-1", workspace_name: "worker-1", description: "WS1 CL", kind: "work", turn_count: 1, file_count: 1, is_unopened: false }],
      files: [],
    }),
  });

  const cx = makeTestCx();
  cx.trackSpawns = false;
  const panel = new env.Panel();
  panel.init(cx);
  cx.trackSpawns = true;
  panel.tick(cx, false);
  await cx.flush();

  assert.equal(panel.activeAgent?.workspaceId, "ws-1");

  // 1. Scope to ws-2 + CL #300 -> switching back to Auto (null, resolves to ws-1) MUST clear CL #300
  panel.setRecentWsScope("ws-2", cx);
  panel.setRecentClFilter("300", cx);
  await cx.flush();
  assert.equal(panel.recentWsScope, "ws-2");
  assert.equal(panel.recentClFilter, "300");

  panel.setRecentWsScope(null, cx);
  await cx.flush();
  assert.equal(panel.recentWsScope, null);
  assert.equal(panel.recentClFilter, null, "switching to Auto (ws-1) must clear ws-2-only numbered CL #300");
  assert.equal(env.recentFetches.at(-1).opts.cl, undefined);

  // 2. Scope to ws-2 + default -> switching to Auto keeps "default"
  panel.setRecentWsScope("ws-2", cx);
  panel.setRecentClFilter("default", cx);
  await cx.flush();
  panel.setRecentWsScope(null, cx);
  await cx.flush();
  assert.equal(panel.recentClFilter, "default", "switching to Auto must keep default CL filter");

  // 3. Scope to ws-2 + unopened -> switching to Auto keeps "unopened"
  panel.setRecentWsScope("ws-2", cx);
  panel.setRecentClFilter("unopened", cx);
  await cx.flush();
  panel.setRecentWsScope(null, cx);
  await cx.flush();
  assert.equal(panel.recentClFilter, "unopened", "switching to Auto must keep unopened CL filter");

  // 4. Scope to __all__ + CL #100 (owned by active ws-1) -> switching to Auto keeps CL #100
  panel.setRecentWsScope("__all__", cx);
  panel.setRecentClFilter("100", cx);
  await cx.flush();
  panel.setRecentWsScope(null, cx);
  await cx.flush();
  assert.equal(panel.recentClFilter, "100", "switching to Auto must keep numbered CL owned by active ws-1");
});

test("GPUI panel.js R3: grouped multi-CL recentFileRow omits redundant per-row CL pill while flat single-CL keeps it", async () => {
  const makeFile = (rel, cl, isOpened = true) => ({
    workspace_id: "ws-1",
    workspace_name: "worker-1",
    p4client: "dev_w1",
    depot_path: isOpened ? `//depot/${rel}` : null,
    rel_path: rel,
    local_path: `/work/ws-1/${rel}`,
    action: isOpened ? "edit" : "add",
    cl: isOpened ? cl : "",
    file_type: "text",
    is_opened: isOpened,
    is_binary: false,
    added: 3,
    deleted: 1,
    modified_at_ms: 1700000010000,
    baseline_source: "turn_start",
  });

  let multiCl = true;
  const storage = new Map([["px-sidecar-recent-mode:local", "last-turn"]]);
  const env = loadPanelModule({
    storage,
    spaces: [{ id: "sp-1", active: true, folder: "/work/ws-1", tabs: [{ id: "t-1", active: true }] }],
    terminals: [{ id: "t1", agent: "claude", status: "done", turn: 2, cwd: "/work/ws-1" }],
    fetchTree: async () => ({
      generated_at: "2027-01-01T08:00:00Z",
      cached: true,
      workspaces: [{ workspace_id: "ws-1", name: "worker-1", p4client: "dev_w1", role: "worker", root_path: "/work/ws-1", opened_total: 2, changelists: [] }],
      active_overlaps: [],
      pending_approvals: [],
    }),
    fetchRecent: async () => ({
      generated_at: "2027-01-01T08:00:00Z",
      window: "last-turn",
      effective_window: "last-turn",
      workspace_id: "ws-1",
      workspace_name: "worker-1",
      turn: { id: 20, logical_turn: 2, status: "done", is_live: false, file_count: multiCl ? 2 : 1 },
      available_turns: [{ id: 20, logical_turn: 2, status: "done", is_live: false, file_count: multiCl ? 2 : 1 }],
      available_cls: [],
      files: multiCl
        ? [makeFile("A.cpp", "100"), makeFile("B.cpp", "200")]
        : [makeFile("A.cpp", "100")],
    }),
  });

  const cx = makeTestCx();
  cx.trackSpawns = false;
  const panel = new env.Panel();
  panel.init(cx);
  cx.trackSpawns = true;
  panel.tick(cx, false);
  await cx.flush();

  const c = palette(true, "default");

  // Multi-CL grouped view: group headers show CL #100 / CL #200, rows omit inline CL pills, tooltips retain CL info
  assert.equal(panel.recentIsGrouped, true);
  const grp100 = panel.recentDisplayRows.find((r) => r.kind === "recent-group" && r.cl === "100");
  assert.ok(grp100, "expected CL #100 group header");
  assert.ok(collectNodeText(panel.recentGroupRow(grp100, FAKE_THEME, c)).includes("CL #100"));

  const rowAGrouped = panel.recentFileRow(panel.recentFileBy.get("rf:ws-1\0A.cpp"), FAKE_THEME, c);
  assert.equal(collectNodeText(rowAGrouped).includes("CL #100"), false, "grouped recentFileRow must omit redundant CL #100 pill");
  assert.match(String(rowAGrouped._tooltip || ""), /CL #100/, "grouped recentFileRow tooltip must keep CL #100");

  // Single-CL flat view: recentIsGrouped is false, row keeps inline CL #100 pill
  multiCl = false;
  panel.refreshRecent(cx, true);
  await cx.flush();
  assert.equal(panel.recentIsGrouped, false);
  const rowAFlat = panel.recentFileRow(panel.recentFileBy.get("rf:ws-1\0A.cpp"), FAKE_THEME, c);
  assert.ok(collectNodeText(rowAFlat).includes("CL #100"), "flat single-CL recentFileRow must retain CL #100 pill");
});

test("GPUI panel.js R3: per-host DIFF_CACHE cap ensures seeding 12 files on vps does NOT evict local cached diffs", async () => {
  const px = loadPxModule();
  const makeFiles = (wsId, prefix, count, turnId) =>
    Array.from({ length: count }, (_, i) => ({
      workspace_id: wsId,
      workspace_name: wsId,
      p4client: `dev_${wsId}`,
      depot_path: `//depot/${prefix}${String(i).padStart(2, "0")}.cpp`,
      rel_path: `${prefix}${String(i).padStart(2, "0")}.cpp`,
      local_path: `/work/${wsId}/${prefix}${String(i).padStart(2, "0")}.cpp`,
      action: "edit",
      cl: "100",
      file_type: "text",
      is_opened: true,
      is_binary: false,
      added: 1,
      deleted: 0,
      modified_at_ms: 1700000099000 - i * 1000,
      baseline_source: "turn_start",
      diff: {
        lines: ["@@ -1,1 +1,2 @@", `+${prefix}_${i}`],
        truncated: false,
        note: null,
        diff_basis: "turn",
        basis_label: `Turn #${turnId} (turn_start)`,
      },
    }));

  const sharedState = new Map();
  const storage = new Map([
    ["px-sidecar-recent-mode:local", "last-turn"],
    ["px-sidecar-recent-mode:vps", "last-turn"],
  ]);
  const env = loadPanelModule({
    sharedState,
    storage,
    spaces: [{ id: "sp-local", active: true, folder: "/work/ws-local", tabs: [{ id: "t-l", active: true }] }],
    terminals: [
      { id: "t1", agent: "claude", status: "done", turn: 1, cwd: "/work/ws-local" },
      { id: "vps/t2", on: "vps", agent: "claude", status: "done", turn: 2, cwd: "/srv/ws-vps" },
    ],
    fetchTree: async (target) => ({
      generated_at: "2027-01-01T08:00:00Z",
      cached: true,
      workspaces: target.on === "vps"
        ? [{ workspace_id: "ws-vps", name: "ws-vps", p4client: "dev_ws-vps", role: "worker", root_path: "/srv/ws-vps", opened_total: 14, changelists: [] }]
        : [{ workspace_id: "ws-local", name: "ws-local", p4client: "dev_ws-local", role: "worker", root_path: "/work/ws-local", opened_total: 4, changelists: [] }],
      active_overlaps: [],
      pending_approvals: [],
    }),
    fetchRecent: async (target) => {
      if (target.on === "vps") {
        return {
          generated_at: "2027-01-01T08:00:05Z",
          window: "last-turn",
          effective_window: "last-turn",
          workspace_id: "ws-vps",
          workspace_name: "ws-vps",
          turn: { id: 200, logical_turn: 2, status: "done", is_live: false, file_count: 14, cl_number: "100" },
          available_turns: [{ id: 200, logical_turn: 2, status: "done", is_live: false, file_count: 14, cl_number: "100" }],
          available_cls: [],
          files: makeFiles("ws-vps", "Vps", 14, 200),
        };
      }
      return {
        generated_at: "2027-01-01T08:00:00Z",
        window: "last-turn",
        effective_window: "last-turn",
        workspace_id: "ws-local",
        workspace_name: "ws-local",
        turn: { id: 100, logical_turn: 1, status: "done", is_live: false, file_count: 4, cl_number: "100" },
        available_turns: [{ id: 100, logical_turn: 1, status: "done", is_live: false, file_count: 4, cl_number: "100" }],
        available_cls: [],
        files: makeFiles("ws-local", "Local", 4, 100),
      };
    },
  });

  const cx = makeTestCx();
  cx.trackSpawns = false;
  const panel = new env.Panel();
  panel.init(cx);
  cx.trackSpawns = true;

  // 1. Seed 4 diffs on local host ""
  panel.tick(cx, false);
  await cx.flush();
  const localKeysBefore = Object.keys(sharedState.get("perforce-sidecar.diff-cache")?.entries ?? {})
    .filter((k) => k.split("|")[0] === "");
  assert.equal(localKeysBefore.length, 4, "local host should seed 4 diffs");

  // 2. Switch to remote host "vps" and seed 12 diffs (from 14 files)
  env.setSpaces([{ id: "sp-vps", active: true, machine: "vps", folder: "/srv/ws-vps", tabs: [{ id: "t-v", active: true }] }]);
  panel.tick(cx, true);
  await cx.flush();

  const entries = sharedState.get("perforce-sidecar.diff-cache")?.entries ?? {};
  const allKeys = Object.keys(entries);
  const localKeysAfter = allKeys.filter((k) => k.split("|")[0] === "");
  const vpsKeysAfter = allKeys.filter((k) => k.split("|")[0] === "vps");

  assert.equal(vpsKeysAfter.length, 12, "vps host must cap at DIFF_CACHE_MAX (12) entries");
  assert.equal(localKeysAfter.length, 4, "seeding 12 files on vps must NOT evict any local host cached diffs");
  for (let i = 0; i < 4; i++) {
    const localKey = px.makeDiffCacheKey(
      "",
      "ws-local",
      `//depot/Local${String(i).padStart(2, "0")}.cpp`,
      `Local${String(i).padStart(2, "0")}.cpp`,
      null,
      { sinceTurn: 100, relPath: `Local${String(i).padStart(2, "0")}.cpp` },
    );
    assert.ok(entries[localKey], `local cached diff Local0${i}.cpp must survive vps 12-file batch`);
  }
});

test("GPUI panel.js R5: revisiting a cached 0-edit historical turn clears selKey and shared SELECTION", async () => {
  const sharedState = new Map();
  const storage = new Map([["px-sidecar-recent-mode:local", "last-turn"]]);
  let recentCalls = 0;
  const env = loadPanelModule({
    sharedState,
    storage,
    spaces: [{ id: "sp-1", active: true, machine: null, folder: "/work/ws-1", tabs: [{ id: "t1", active: true }] }],
    panes: [{ pane: "p1", tab: "t1", cwd: "/work/ws-1", terminal: "term1" }],
    focused: { space: "sp-1", pane: "p1", cwd: "/work/ws-1", terminal: "term1" },
    terminals: [{ id: "term1", agent: "claude", cwd: "/work/ws-1", status: "done", turn: 3, reported: true }],
    fetchTree: async () => ({
      cached: true,
      workspaces: [
        {
          workspace_id: "ws-1", name: "worker-1", p4client: "dev_w1", root_path: "/work/ws-1",
          role: "worker", opened_total: 1,
          changelists: [{ change: "100", description: "CL 100", files: [] }],
        },
      ],
      active_overlaps: [],
      pending_approvals: [],
    }),
    fetchRecent: async (_target, opts = {}) => {
      recentCalls++;
      const avail = [
        { id: 30, logical_turn: 3, status: "done", is_live: false, file_count: 1, cl_number: "100", materialized_at_ms: 1700000030000 },
        { id: 20, logical_turn: 2, status: "done", is_live: false, file_count: 0, cl_number: "100", materialized_at_ms: 1700000020000 },
      ];
      if (opts.turnId === 20) {
        return {
          window: "last-turn",
          effective_window: "last-turn",
          workspace_id: "ws-1",
          workspace_name: "worker-1",
          turn: avail[1],
          available_turns: avail,
          available_cls: [],
          files: [],
        };
      }
      return {
        window: "last-turn",
        effective_window: "last-turn",
        workspace_id: "ws-1",
        workspace_name: "worker-1",
        turn: avail[0],
        available_turns: avail,
        available_cls: [],
        files: [{
          workspace_id: "ws-1", workspace_name: "worker-1", p4client: "dev_w1",
          depot_path: "//depot/Turn3.cpp", rel_path: "Turn3.cpp", local_path: "/work/ws-1/Turn3.cpp",
          action: "edit", cl: "100", file_type: "text", is_opened: true, is_binary: false,
          added: 2, deleted: 0, modified_at_ms: 1700000030000, baseline_source: "turn_start",
          diff: { lines: ["@@ -1,1 +1,3 @@", "+a", "+b"], truncated: false, note: null, diff_basis: "turn", basis_label: "Turn #3 (turn_start)" },
        }],
      };
    },
  });

  const cx = makeTestCx();
  cx.trackSpawns = false;
  const panel = new env.Panel();
  panel.init(cx);
  cx.trackSpawns = true;
  panel.tick(cx, false);
  await cx.flush();

  assert.equal(panel.selKey, "rf:ws-1\0Turn3.cpp");
  assert.equal(sharedState.get("perforce-sidecar.selection")?.byHost?.[""]?.rel, "Turn3.cpp");

  // Visit historical 0-edit turn #20 (populates turnCache)
  panel.selectTurnById(20, cx);
  await cx.flush();
  assert.equal(panel.selKey, null);
  assert.equal(sharedState.get("perforce-sidecar.selection")?.byHost?.[""], null);

  // Return to latest turn #30 -> auto-selects Turn3.cpp again
  panel.jumpToLatestTurn(cx);
  await cx.flush();
  assert.equal(panel.selKey, "rf:ws-1\0Turn3.cpp");
  assert.equal(sharedState.get("perforce-sidecar.selection")?.byHost?.[""]?.rel, "Turn3.cpp");

  // Revisit cached 0-edit historical turn #20 (cache hit -> zero extra fetchRecent!)
  const callsBefore = recentCalls;
  panel.selectTurnById(20, cx);
  await cx.flush();
  assert.equal(recentCalls, callsBefore, "revisiting cached 0-edit materialized turn must hit turnCache");
  assert.equal(panel.selKey, null, "cached 0-edit turn must clear selKey");
  assert.equal(sharedState.get("perforce-sidecar.selection")?.byHost?.[""], null, "cached 0-edit turn must clear shared SELECTION");
});

test("GPUI panel.js R5: Auto-scope cross-workspace agent switch clears incompatible numbered recentClFilter", async () => {
  const sharedState = new Map();
  const storage = new Map([["px-sidecar-recent-mode:local", "last-turn"]]);
  const env = loadPanelModule({
    sharedState,
    storage,
    spaces: [{ id: "sp-1", active: true, machine: null, folder: "/work/ws-1", tabs: [{ id: "t1", active: true }] }],
    panes: [
      { pane: "p1", tab: "t1", cwd: "/work/ws-1", terminal: "term1" },
      { pane: "p2", tab: "t1", cwd: "/work/ws-2", terminal: "term2" },
    ],
    focused: { space: "sp-1", pane: "p1", cwd: "/work/ws-1", terminal: "term1" },
    terminals: [
      { id: "term1", agent: "claude", cwd: "/work/ws-1", status: "done", turn: 1, reported: true },
      { id: "term2", agent: "codex", cwd: "/work/ws-2", status: "done", turn: 1, reported: true },
    ],
    fetchTree: async () => ({
      cached: true,
      workspaces: [
        {
          workspace_id: "ws-1", name: "worker-1", p4client: "dev_w1", root_path: "/work/ws-1",
          role: "worker", opened_total: 1,
          changelists: [{ change: "100", description: "WS1 CL 100", files: [] }],
        },
        {
          workspace_id: "ws-2", name: "worker-2", p4client: "dev_w2", root_path: "/work/ws-2",
          role: "worker", opened_total: 1,
          changelists: [{ change: "200", description: "WS2 CL 200", files: [] }],
        },
      ],
      active_overlaps: [],
      pending_approvals: [],
    }),
    fetchRecent: async (_target, opts = {}) => ({
      window: "last-turn",
      effective_window: "last-turn",
      workspace_id: opts.workspace || "ws-1",
      workspace_name: opts.workspace === "ws-2" ? "worker-2" : "worker-1",
      cl_filter: opts.cl ?? null,
      turn: { id: 10, logical_turn: 1, status: "done", is_live: false, file_count: 0 },
      available_turns: [{ id: 10, logical_turn: 1, status: "done", is_live: false, file_count: 0 }],
      available_cls: [
        { cl: "100", workspace_id: "ws-1", workspace_name: "worker-1", description: "WS1 CL 100", kind: "work", turn_count: 1, file_count: 1, is_unopened: false },
      ],
      files: [],
    }),
  });

  const cx = makeTestCx();
  cx.trackSpawns = false;
  const panel = new env.Panel();
  panel.init(cx);
  cx.trackSpawns = true;
  panel.tick(cx, false);
  await cx.flush();

  // In Auto scope (recentWsScope === null), filter to WS1's CL #100
  assert.equal(panel.recentWsScope, null);
  panel.setRecentClFilter("100", cx);
  await cx.flush();
  assert.equal(panel.recentClFilter, "100");

  // Focus switches to term2 in ws-2 -> syncSpaceContext clears incompatible CL #100
  env.setFocused({ space: "sp-1", pane: "p2", cwd: "/work/ws-2", terminal: "term2" });
  panel.tick(cx, false);
  await cx.flush();
  assert.equal(panel.activeAgent?.workspaceId, "ws-2");
  assert.equal(panel.recentClFilter, null, "switching focused agent to ws-2 in Auto scope must clear ws-1 CL #100 filter");

  // Non-numbered filter ("unopened") stays preserved across cross-workspace Auto focus switch
  panel.setRecentClFilter("unopened", cx);
  await cx.flush();
  env.setFocused({ space: "sp-1", pane: "p1", cwd: "/work/ws-1", terminal: "term1" });
  panel.tick(cx, false);
  await cx.flush();
  assert.equal(panel.recentClFilter, "unopened", "cross-workspace Auto switch must keep non-numbered 'unopened' filter");

  // Pinning an agent in another workspace via selectAgentByAddr clears incompatible numbered CL
  panel.setRecentClFilter("100", cx);
  await cx.flush();
  assert.equal(panel.recentClFilter, "100");
  panel.selectAgentByAddr("term2", cx);
  await cx.flush();
  assert.equal(panel.activeAgent?.workspaceId, "ws-2");
  assert.equal(panel.recentClFilter, null, "selectAgentByAddr to ws-2 in Auto scope must clear ws-1 CL #100");

  // Unpinning back to focused term1 in ws-1 clears ws-2's numbered CL #200
  panel.setRecentClFilter("200", cx);
  await cx.flush();
  assert.equal(panel.recentClFilter, "200");
  panel.unpinAgent(cx);
  await cx.flush();
  assert.equal(panel.activeAgent?.workspaceId, "ws-1");
  assert.equal(panel.recentClFilter, null, "unpinAgent back to ws-1 in Auto scope must clear ws-2 CL #200");
});

/* -------------------------------------------------------------------------- */
/* Option 3: Inline Turn Timeline, File Previews, Ranges, & Wide Diff Sync    */
/* -------------------------------------------------------------------------- */

test("recent.js: formatTurnFilesPreview, formatTurnRangeLabel, normalizeTurnRangeSelection, filterVisibleTurns, and findSinceLastReviewedCandidate", () => {
  assert.equal(Recent.MODE_LABELS["last-turn"], "Turns");
  assert.equal(
    Recent.formatTurnFilesPreview(["PlayerCharacter.h", "Weapon.cpp", "DashAbility.cpp"], 4, 34),
    "PlayerCharacter.h, Weapon.cpp +2",
  );
  assert.equal(Recent.formatTurnFilesPreview(["VeryLongFileNameHere.cpp"], 1, 10), "VeryLongFileNameHere.cpp");
  assert.equal(Recent.formatTurnFilesPreview([], 0), "");

  const t1 = { id: 10, logical_turn: 1, status: "done", is_live: false, file_count: 2, files_preview: ["A.cpp", "B.cpp"] };
  const t2 = { id: 20, logical_turn: 2, status: "done", is_live: false, file_count: 0, files_preview: [] };
  const t3 = { id: 30, logical_turn: 3, status: "done", is_live: false, file_count: 1, files_preview: ["C.cpp"] };
  const t4 = { id: 40, logical_turn: 4, status: "done", is_live: false, file_count: 1, files_preview: ["D.cpp"] };
  const avail = [t4, t3, t2, t1]; // newest-first

  assert.equal(Recent.formatTurnRangeLabel(t1, t4), "Turns #1–#4");
  assert.equal(Recent.formatTurnRangeLabel(t1, t4, { preferLatestLabel: true, isToLatest: true }), "Turn #1 → Latest");
  assert.equal(Recent.formatTurnRangeLabel(t3, t3), "Turn #3");
  assert.equal(Recent.formatBasisLabel({ kind: "turn_range", fromTurn: 2, toTurn: 4 }), "Turns #2–#4");

  // Order-insensitive normalization
  const rFwd = Recent.normalizeTurnRangeSelection(10, 40, avail);
  const rRev = Recent.normalizeTurnRangeSelection(40, 10, avail);
  assert.equal(rFwd.fromTurnId, 10);
  assert.equal(rFwd.toTurnId, null); // 40 is newest (index 0)
  assert.equal(rFwd.turnCount, 4);
  assert.equal(rFwd.isToLatest, true);
  assert.equal(rFwd.isSingle, false);
  assert.deepEqual(rRev, rFwd);

  const rBounded = Recent.normalizeTurnRangeSelection(30, 10, avail);
  assert.equal(rBounded.fromTurnId, 10);
  assert.equal(rBounded.toTurnId, 30);
  assert.equal(rBounded.turnCount, 3);
  assert.equal(rBounded.isToLatest, false);

  const rSingle = Recent.normalizeTurnRangeSelection(30, 30, avail);
  assert.equal(rSingle.isSingle, true);

  // filterVisibleTurns hides 0f turns unless pinned or live
  const filt = Recent.filterVisibleTurns(avail, { hideEmpty: true, activeTurnId: 40 });
  assert.deepEqual(filt.visibleTurns.map((t) => t.id), [40, 30, 10]);
  assert.equal(filt.hiddenEmptyCount, 1);
  assert.equal(filt.totalEmptyCount, 1);

  const filtPinned = Recent.filterVisibleTurns(avail, { hideEmpty: true, activeTurnId: 20 });
  assert.deepEqual(filtPinned.visibleTurns.map((t) => t.id), [40, 30, 20, 10]);
  assert.equal(filtPinned.hiddenEmptyCount, 0);

  // findSinceLastReviewedCandidate detects newest fully-reviewed historical turn
  const reviewed = new Set([
    Recent.makeReviewKey({ turnId: 10, wsId: "ws-1", relPath: "A.cpp" }),
    Recent.makeReviewKey({ turnId: 10, wsId: "ws-1", relPath: "B.cpp" }),
  ]);
  assert.equal(Recent.countReviewedForTurn(10, reviewed), 2);
  const sinceRev = Recent.findSinceLastReviewedCandidate(avail, reviewed);
  assert.ok(sinceRev);
  assert.equal(sinceRev.reviewedTurn.id, 10);
  assert.equal(sinceRev.fromTurn.id, 20);
  assert.equal(sinceRev.toTurn.id, 40);
  assert.equal(sinceRev.newTurnCount, 3);

  // formatTurnPickerItem includes files_preview and reviewed progress in sublabel
  const picked = Recent.formatTurnPickerItem(t1, { reviewedCount: 2 });
  assert.ok(picked.sublabel.includes("A.cpp, B.cpp"), `expected files preview in sublabel, got: ${picked.sublabel}`);
  assert.ok(picked.sublabel.includes("2/2 reviewed"), `expected reviewed count in sublabel, got: ${picked.sublabel}`);

  // formatBasisProvenance handles range (live, frozen, fallback)
  const provLive = Recent.formatBasisProvenance({
    meta: { basis_label: "Turns #2–#4 (turn_start)" },
    selBasis: { isRange: true, isHistorical: false, rangeTurnCount: 3, fromTurnLogical: 2, toTurnLogical: 4, label: "Turns #2–#4" },
    showingRecent: true,
  });
  assert.equal(provLive.comparisonText, "Turn #2 start → Working copy (3 turns)");

  const provFrozen = Recent.formatBasisProvenance({
    meta: { basis_label: "Turns #1–#3 (turn_start)" },
    selBasis: { isRange: true, isHistorical: true, rangeTurnCount: 3, fromTurnLogical: 1, toTurnLogical: 3, label: "Turns #1–#3" },
    showingRecent: true,
  });
  assert.equal(provFrozen.comparisonText, "Turn #1 start → Turn #3 end (3 turns) (frozen)");

  const bc = Recent.formatScopeBreadcrumb({
    workspaceName: "worker-1",
    clFilter: "100",
    turnRange: { from_turn: t1, to_turn: t3 },
  });
  assert.equal(bc, "worker-1 · CL #100 · Turns #1–#3");
});

test("px.js: fetchRecent, fetchFileDiff, and makeDiffCacheKey emit exact --from-turn / --to-turn range args", async () => {
  const calls = [];
  const px = loadPxModule({
    exec: async (_cmd, args) => {
      calls.push(Array.from(args));
      return { code: 0, stdout: JSON.stringify({ files: [], lines: [] }), stderr: "" };
    },
  });

  await px.fetchRecent({ cwd: "/w", on: null }, { window: "last-turn", fromTurn: 10, toTurn: 30, includeDiffs: true });
  assert.deepEqual(calls[0], ["recent", "--window", "last-turn", "--from-turn", "10", "--to-turn", "30", "--include-diffs", "--json"]);

  await px.fetchRecent({ cwd: "/w", on: null }, { window: "last-turn", fromTurn: 10 });
  assert.deepEqual(calls[1], ["recent", "--window", "last-turn", "--from-turn", "10", "--json"]);

  await px.fetchFileDiff({ cwd: "/w", on: null }, "ws-1", "//depot/A.cpp", 1500, null, { fromTurn: 10, toTurn: 30, relPath: "A.cpp" });
  assert.deepEqual(calls[2], ["file-diff", "--workspace", "ws-1", "--depot", "//depot/A.cpp", "--rel-path", "A.cpp", "--limit", "1500", "--from-turn", "10", "--to-turn", "30", "--json"]);

  assert.equal(
    px.makeDiffCacheKey("", "ws-1", "//depot/A.cpp", "A.cpp", null, { fromTurn: 10, toTurn: 30 }),
    "|ws-1|//depot/A.cpp|A.cpp||range:10:30",
  );
  assert.equal(
    px.makeDiffCacheKey("", "ws-1", "//depot/A.cpp", "A.cpp", null, { fromTurn: 10 }),
    "|ws-1|//depot/A.cpp|A.cpp||range:10:latest",
  );
});

test("GPUI panel.js + diff.js: inline Turn Timeline, Hide 0f, Range pick (R), Since #N, Since reviewed, right-click menu, Esc cascade, and Wide Diff turn stepping", async () => {
  const now = Date.now();
  const turns = [
    { id: 40, logical_turn: 4, status: "done", is_live: false, file_count: 1, added_total: 8, deleted_total: 2, cl_number: "100", agent_name: "claude", terminal_id: "t1", ended_at_ms: now - 30_000, materialized_at_ms: now - 25_000, files_preview: ["Weapon.cpp"] },
    { id: 30, logical_turn: 3, status: "done", is_live: false, file_count: 0, added_total: 0, deleted_total: 0, cl_number: "100", agent_name: "claude", terminal_id: "t1", ended_at_ms: now - 90_000, materialized_at_ms: now - 85_000, files_preview: [] },
    { id: 20, logical_turn: 2, status: "done", is_live: false, file_count: 2, added_total: 20, deleted_total: 5, cl_number: "100", agent_name: "claude", terminal_id: "t1", ended_at_ms: now - 180_000, materialized_at_ms: now - 175_000, files_preview: ["Combat.cpp", "Dash.cpp"] },
    { id: 10, logical_turn: 1, status: "done", is_live: false, file_count: 1, added_total: 12, deleted_total: 0, cl_number: "100", agent_name: "claude", terminal_id: "t1", ended_at_ms: now - 300_000, materialized_at_ms: now - 295_000, files_preview: ["Combat.cpp"] },
  ];

  const mkFile = (rel, added, deleted) => ({
    workspace_id: "ws-1", workspace_name: "agent-combat", p4client: "dev_combat",
    depot_path: `//depot/Game/${rel}`, rel_path: `Game/${rel}`, action: "edit",
    cl: "100", is_opened: true, is_binary: false, added, deleted,
    modified_at_ms: now - 10_000, baseline_source: "turn_start",
    diff: { lines: ["@@ -1,1 +1,2 @@", " int x = 1;", `+int y = ${added};`], truncated: false, note: null, diff_basis: "turn", basis_label: "Turn (turn_start)" },
  });

  const sharedState = new Map();
  const storage = new Map();
  const recentCalls = [];
  const env = loadPanelModule({
    sharedState,
    storage,
    spaces: [{ id: "sp-1", active: true, folder: "/work/ws-1", tabs: [{ id: "t-1", active: true }] }],
    panes: [{ pane: "p1", tab: "t-1", cwd: "/work/ws-1", terminal: "t1" }],
    terminals: [{ id: "t1", agent: "claude", status: "done", turn: 4, cwd: "/work/ws-1" }],
    fetchTree: async () => ({
      generated_at: new Date(now).toISOString(),
      cached: false,
      workspaces: [{
        workspace_id: "ws-1", name: "agent-combat", p4client: "dev_combat", role: "worker",
        root_path: "/work/ws-1", opened_total: 2,
        changelists: [{
          change: "100", cl_number: 100, description: "Combat polish", status: "pending", shelved: false, shelved_count: 0,
          files: [
            { depot_path: "//depot/Game/Weapon.cpp", rel_path: "Game/Weapon.cpp", action: "edit", file_type: "text", have_rev: 1, head_rev: 1 },
            { depot_path: "//depot/Game/Combat.cpp", rel_path: "Game/Combat.cpp", action: "edit", file_type: "text", have_rev: 1, head_rev: 1 },
          ],
        }],
      }],
      active_overlaps: [],
      pending_approvals: [],
    }),
    fetchRecent: async (_target, opts) => {
      recentCalls.push({ ...opts });
      if (opts?.fromTurn != null) {
        const fromT = turns.find((x) => x.id === opts.fromTurn) ?? turns[turns.length - 1];
        const toT = opts.toTurn != null ? (turns.find((x) => x.id === opts.toTurn) ?? turns[0]) : turns[0];
        const fromIdx = turns.findIndex((x) => x.id === fromT.id);
        const toIdx = turns.findIndex((x) => x.id === toT.id);
        return {
          generated_at: new Date(now).toISOString(),
          window: "last-turn",
          effective_window: "turn-range",
          turn: toT,
          turn_range: {
            from_turn: fromT,
            to_turn: toT,
            turn_count: Math.abs(fromIdx - toIdx) + 1,
            is_to_latest: toIdx === 0,
          },
          available_turns: turns,
          available_cls: [],
          files: [mkFile("Combat.cpp", 28, 7), mkFile("Weapon.cpp", 8, 2)],
        };
      }
      const targetTurn = opts?.turnId != null ? (turns.find((x) => x.id === opts.turnId) ?? turns[0]) : turns[0];
      const files = targetTurn.id === 30
        ? []
        : targetTurn.id === 20
          ? [mkFile("Combat.cpp", 15, 3), mkFile("Dash.cpp", 5, 2)]
          : [mkFile(targetTurn.files_preview[0] || "Weapon.cpp", targetTurn.added_total, targetTurn.deleted_total)];
      return {
        generated_at: new Date(now).toISOString(),
        window: "last-turn",
        effective_window: "last-turn",
        turn: targetTurn,
        turn_range: null,
        available_turns: turns,
        available_cls: [],
        files,
      };
    },
  });

  const cx = makeTestCx();
  cx.trackSpawns = false;
  const panel = new env.Panel();
  panel.init(cx);
  cx.trackSpawns = true;
  panel.tick(cx, false);
  await cx.flush();

  // Switch into Turns mode and press T -> opens inline Turn Timeline
  panel.setRecentMode("last-turn", cx);
  await cx.flush();
  assert.equal(panel.turnListOpen, false);
  panel.key({ key: "T" }, cx);
  assert.equal(panel.turnListOpen, true);

  let tree = panel.render(cx);
  assert.ok(findNodeById(tree, "px-turn-timeline"), "inline turn timeline must render when turnListOpen=true");
  let turnList = findAllNodes(tree, (n) => n._tag === "v_virtual_list" && n._id === "px-turn-list")[0];
  assert.equal(turnList._count, 4);
  // Zero .on_click on virtualized turn rows & file previews shown in row text
  const renderedTurnRows = turnList._renderRange({ start: 0, end: 4 });
  for (const r of renderedTurnRows) assert.equal(r._onClick, null);
  assert.ok(collectNodeText(renderedTurnRows[2]).join(" ").includes("Combat.cpp, Dash.cpp"));

  // Toggle Hide 0f -> hides Turn #3 (0f), persists preference, renders footer "Show 1 empty turn"
  findNodeById(tree, "px-turn-hide-empty")._onClick({}, cx);
  assert.equal(panel.hideEmptyTurns, true);
  assert.equal(storage.get("px-sidecar-hide-empty:local"), "1");
  tree = panel.render(cx);
  turnList = findAllNodes(tree, (n) => n._tag === "v_virtual_list" && n._id === "px-turn-list")[0];
  assert.equal(turnList._count, 3, "empty Turn #3 must be hidden when hideEmptyTurns=true");
  assert.ok(findNodeById(tree, "px-turn-show-empty"), "expected Show 1 empty turn footer");

  // Click Turn #1 -> selects Turn #1, shows "Since #1 →" button; mark its file reviewed so "Since reviewed" appears later
  turnList._onItemClick("turn:10", cx);
  await cx.flush();
  assert.equal(panel.recentTurnId, 10);
  assert.equal(panel.turnListOpen, true, "inline timeline stays open while auditioning turns");
  panel.toggleReviewed(panel.selKey, cx); // marks Game/Combat.cpp reviewed in Turn #1 (1/1)
  tree = panel.render(cx);
  assert.ok(findNodeById(tree, "px-turn-since-selected"), "expected Since #1 → shortcut on historical turn");
  assert.ok(findNodeById(tree, "px-turn-since-reviewed"), "expected Since reviewed shortcut when Turn #1 is 1/1 reviewed");

  // Click "Since #1 →" -> fetches range fromTurn=10 to latest!
  findNodeById(tree, "px-turn-since-selected")._onClick({}, cx);
  await cx.flush();
  assert.equal(panel.turnRangeFromId, 10);
  assert.equal(panel.turnRangeToId, null);
  assert.equal(recentCalls.at(-1).fromTurn, 10);
  assert.equal(recentCalls.at(-1).toTurn, undefined);

  tree = panel.render(cx);
  assert.ok(findNodeById(tree, "px-turn-range-badge"), "expected Range badge in turn bar");
  assert.match(collectNodeText(findNodeById(tree, "px-turn-picker-trigger")).join(" "), /Turns #1–#4/);

  // Right-click Turn #2 in timeline -> context menu offers range options
  panel.turnItemMenu("turn:20");
  const ctxMenu = env.overlays.at(-1).props.menu;
  assert.ok(ctxMenu.some((m) => m.action === "select-turn-range" && m.payload.fromTurnId === 20));

  // Press R -> enters range pick mode; clicking Turn #2 while anchored at Turn #1 sets bounded range Turns #1–#2
  panel.key({ key: "R" }, cx);
  assert.equal(panel.turnRangePickMode, true);
  turnList._onItemClick("turn:20", cx);
  await cx.flush();
  assert.equal(panel.turnRangePickMode, false);
  assert.equal(panel.turnRangeFromId, 10);
  assert.equal(panel.turnRangeToId, 20);
  assert.equal(recentCalls.at(-1).fromTurn, 10);
  assert.equal(recentCalls.at(-1).toTurn, 20);

  // Sync Wide Diff Pane: verifies #pxd-turn-nav, #pxd-range-badge, and `,` / `.` / `0` turn navigation!
  const diffEnv = loadDiffModule({
    sharedState,
    spaces: [{ id: "sp-1", active: true, folder: "/work/ws-1", tabs: [{ id: "t-1", active: true }] }],
    panes: [{ pane: "p-diff", tab: "t-1", mod: "perforce-sidecar" }],
    props: { view: "diff", space: "sp-1", on: null },
  });
  const diffPane = new diffEnv.DiffPane();
  diffPane.init(cx);
  diffPane.render(cx);
  await cx.flush();
  const diffTree = diffPane.render(cx);
  assert.ok(findNodeById(diffTree, "pxd-turn-nav"), "Wide Diff Pane must show turn stepper in Turns mode");
  assert.ok(findNodeById(diffTree, "pxd-range-badge"), "Wide Diff Pane must show Range provenance badge");
  assert.match(collectNodeText(findNodeById(diffTree, "pxd-turn-nav")).join(" "), /Turns #1–#2/);

  // Press `0` in Wide Diff Pane -> jumps panel back to latest single turn!
  diffPane.key({ key: "0" }, cx);
  panel.pollSharedRequests(cx);
  await cx.flush();
  assert.equal(panel.turnRangeFromId, null);
  assert.equal(panel.recentTurnId, null);

  // Esc unwind: Range Pick Mode -> closes Turn Timeline -> closes Diff
  panel.key({ key: "R" }, cx);
  assert.equal(panel.turnRangePickMode, true);
  panel.key({ key: "escape" }, cx);
  assert.equal(panel.turnRangePickMode, false);
  assert.equal(panel.turnListOpen, true);
  panel.key({ key: "escape" }, cx);
  assert.equal(panel.turnListOpen, false);
});

test("GPUI panel.js R2 hardening: reveal-all-cls clears range/timeline, frozen cache hit cancels stale in-flight fetch, Esc exits range, net-0 range empty state, and short-window diff reserve", async () => {
  const now = Date.now();
  const turns = [
    { id: 30, logical_turn: 3, status: "done", is_live: false, file_count: 1, added_total: 4, deleted_total: 1, cl_number: "100", agent_name: "claude", terminal_id: "t1", ended_at_ms: now - 20_000, materialized_at_ms: now - 15_000, files_preview: ["Combat.cpp"] },
    { id: 20, logical_turn: 2, status: "done", is_live: false, file_count: 1, added_total: 6, deleted_total: 2, cl_number: "100", agent_name: "claude", terminal_id: "t1", ended_at_ms: now - 60_000, materialized_at_ms: now - 55_000, files_preview: ["Combat.cpp"] },
    { id: 10, logical_turn: 1, status: "done", is_live: false, file_count: 1, added_total: 5, deleted_total: 0, cl_number: "100", agent_name: "claude", terminal_id: "t1", ended_at_ms: now - 120_000, materialized_at_ms: now - 115_000, files_preview: ["Combat.cpp"] },
  ];
  const mkFile = (added) => ({
    workspace_id: "ws-1", workspace_name: "agent-combat", p4client: "dev_combat",
    depot_path: "//depot/Game/Combat.cpp", rel_path: "Game/Combat.cpp", action: "edit",
    cl: "100", is_opened: true, is_binary: false, added, deleted: 0,
    modified_at_ms: now - 10_000, baseline_source: "turn_start",
    diff: { lines: ["@@ -1,1 +1,2 @@", " int a = 1;", `+int b = ${added};`], truncated: false, note: null, diff_basis: "turn", basis_label: "Turn (turn_start)" },
  });

  let releaseSlowFetch = null;
  let stallNextFetch = false;
  let returnEmptyRange = false;
  const recentCalls = [];
  const env = loadPanelModule({
    spaces: [{ id: "sp-1", active: true, folder: "/work/ws-1", tabs: [{ id: "t-1", active: true }] }],
    panes: [{ pane: "p1", tab: "t-1", cwd: "/work/ws-1", terminal: "t1" }],
    terminals: [{ id: "t1", agent: "claude", status: "done", turn: 3, cwd: "/work/ws-1" }],
    fetchTree: async () => ({
      generated_at: new Date(now).toISOString(),
      cached: false,
      workspaces: [{
        workspace_id: "ws-1", name: "agent-combat", p4client: "dev_combat", role: "worker",
        root_path: "/work/ws-1", opened_total: 1,
        changelists: [{
          change: "100", cl_number: 100, description: "Combat", status: "pending", shelved: false, shelved_count: 0,
          files: [{ depot_path: "//depot/Game/Combat.cpp", rel_path: "Game/Combat.cpp", action: "edit", file_type: "text", have_rev: 1, head_rev: 1 }],
        }],
      }],
      active_overlaps: [],
      pending_approvals: [],
    }),
    fetchRecent: async (_target, opts) => {
      recentCalls.push({ ...opts });
      if (stallNextFetch) {
        stallNextFetch = false;
        await new Promise((resolve) => { releaseSlowFetch = resolve; });
      }
      if (opts?.fromTurn != null) {
        const fromT = turns.find((t) => t.id === opts.fromTurn) ?? turns[2];
        const toT = opts.toTurn != null ? (turns.find((t) => t.id === opts.toTurn) ?? turns[0]) : turns[0];
        const isToLatest = toT.id === turns[0].id;
        return {
          generated_at: new Date(now).toISOString(),
          window: "last-turn",
          effective_window: "turn-range",
          turn: toT,
          turn_range: { from_turn: fromT, to_turn: toT, turn_count: isToLatest ? 3 : 2, is_to_latest: isToLatest },
          available_turns: turns,
          available_cls: [],
          files: returnEmptyRange ? [] : [mkFile(9)],
        };
      }
      const target = opts?.turnId != null ? (turns.find((t) => t.id === opts.turnId) ?? turns[0]) : turns[0];
      return {
        generated_at: new Date(now).toISOString(),
        window: "last-turn",
        effective_window: "last-turn",
        turn: target,
        turn_range: null,
        available_turns: turns,
        available_cls: [],
        files: [mkFile(target.added_total)],
      };
    },
  });

  const cx = makeTestCx();
  cx.trackSpawns = false;
  const panel = new env.Panel();
  panel.init(cx);
  cx.trackSpawns = true;
  panel.tick(cx, false);
  await cx.flush();

  panel.setRecentMode("last-turn", cx);
  await cx.flush();

  // 1. Seed frozen historical Turn #1 (id=10) into turnCache, then start a stalled fetch for Turn #2 (id=20),
  //    then jump back to cached Turn #1 BEFORE Turn #2 resolves -> stale Turn #2 must NOT clobber Turn #1!
  panel.selectTurnById(10, cx);
  await cx.flush();
  assert.equal(panel.recentData.turn.id, 10);

  stallNextFetch = true;
  panel.selectTurnById(20, cx);
  assert.equal(panel.recentBusy, true);
  // Immediately select cached frozen Turn #1 while Turn #2 fetch is still in flight
  panel.selectTurnById(10, cx);
  assert.equal(panel.recentBusy, false, "frozen cache hit must clear recentBusy");
  assert.equal(panel.recentData.turn.id, 10);
  // Resolve the stale Turn #2 fetch -> must be ignored because recentRunId was bumped!
  releaseSlowFetch();
  await cx.flush();
  assert.equal(panel.recentData.turn.id, 10, "stale in-flight Turn #2 must NOT clobber frozen cached Turn #1");

  // 2. Net-0 empty turn range displays accurate range empty state + Return to Latest button
  returnEmptyRange = true;
  panel.setTurnRange(10, 20, cx);
  await cx.flush();
  let tree = panel.render(cx);
  const emptyText = collectNodeText(tree).join(" ");
  assert.ok(emptyText.includes("No net file changes across Turns #1–#2"), `expected net-0 range message, got: ${emptyText}`);
  const returnLatestBtn = findNodeById(tree, "px-recent-range-latest");
  assert.ok(returnLatestBtn, "expected #px-recent-range-latest recovery button");
  returnEmptyRange = false;

  // 3. Esc stage 3 exits active turn range (when timeline is closed) back to latest single turn
  panel.turnListOpen = false;
  panel.key({ key: "escape" }, cx);
  await cx.flush();
  assert.equal(panel.turnRangeFromId, null, "Esc must exit active turn range back to latest single turn");

  // 4. Open-ended range + open inline Turn Timeline + Reveal in All CLs -> clears range, closes timeline, refreshes latest turn
  panel.setTurnRange(10, null, cx);
  await cx.flush();
  panel.turnListOpen = true;
  const callsBeforeReveal = recentCalls.length;
  panel.applyPanelAction({ action: "reveal-all-cls", fk: "ws-1\0//depot/Game/Combat.cpp" }, cx);
  await cx.flush();
  assert.equal(panel.recentMode, "all");
  assert.equal(panel.turnRangeFromId, null, "reveal-all-cls must clear turnRangeFromId");
  assert.equal(panel.turnRangeToId, null, "reveal-all-cls must clear turnRangeToId");
  assert.equal(panel.turnListOpen, false, "reveal-all-cls must close inline turn timeline");
  assert.ok(recentCalls.length > callsBeforeReveal, "reveal-all-cls from open-ended range must refresh latest single turn");
  assert.equal(recentCalls.at(-1).fromTurn, undefined, "refreshed All CLs recent fetch must be single latest turn");

  // 5. Short-window layout (height=480, width=380) & ultra-short (height=360) with Turn Timeline open:
  //    verifies numeric listH leaves >= 96px diff reserve at 480px, proportional split at 360px, and hides #px-turn-meta-bar on empty turns
  panel.setRecentMode("last-turn", cx);
  await cx.flush();
  panel.size = { width: 380, height: 480 };
  panel.turnListOpen = true;
  tree = panel.render(cx);
  assert.ok(findNodeById(tree, "px-turn-bar"), "expected #px-turn-bar");
  assert.ok(findNodeById(tree, "px-turn-meta-bar"), "expected separate #px-turn-meta-bar so #px-turn-bar never crowds at 380px");
  assert.ok(findNodeById(tree, "px-turn-timeline-actions"), "expected scrollable #px-turn-timeline-actions");
  assert.ok(findNodeById(tree, "px-diff-basis-bar"), "inline diff must still render in 480px window with timeline open");
  const listContainer480 = findAllNodes(tree, (n) => n._h != null && n._children?.some((ch) => ch?._id === "px-recent-list"))[0];
  assert.ok(listContainer480 && listContainer480._h > 0, "expected explicit numeric listH on recent list container");
  assert.ok(listContainer480._h <= 120, `expected bounded listH at 480px height, got ${listContainer480._h}`);

  panel.size = { width: 380, height: 360 };
  tree = panel.render(cx);
  const listContainer360 = findAllNodes(tree, (n) => n._h != null && n._children?.some((ch) => ch?._id === "px-recent-list"))[0];
  assert.ok(listContainer360 && listContainer360._h <= 52, `ultra-short 360px viewport must not pin listH > 52, got ${listContainer360?._h}`);

  // 6. Empty rolling window omits redundant #px-turn-meta-bar
  panel.recentData = { ...panel.recentData, turn: null, turn_range: null, files: [] };
  panel.recentMode = "15m";
  tree = panel.render(cx);
  assert.equal(findNodeById(tree, "px-turn-meta-bar"), null, "empty rolling window must omit #px-turn-meta-bar");

  // 7. Open-ended range availableRecentBasis passes concrete toTurn id so px file-diff matches px recent on multi-terminal workspaces
  panel.recentMode = "last-turn";
  panel.recentData = {
    ...panel.recentData,
    turn: turns[0],
    turn_range: { from_turn: turns[2], to_turn: turns[0], turn_count: 3, is_to_latest: true },
    files: [mkFile(9)],
  };
  panel.rebuildRecent();
  const rangeBasis = panel.availableRecentBasis(panel.recentRows[0]);
  assert.equal(rangeBasis.fromTurn, 10);
  assert.equal(rangeBasis.toTurn, 30, "availableRecentBasis must pass concrete toTurn id even when is_to_latest=true");

  // 8. Mode strip tooltip reflects multi-turn browsing/ranges
  tree = panel.render(cx);
  const turnsModeBtn = findNodeById(tree, "px-mode-last-turn");
  assert.match(turnsModeBtn?._tooltip ?? "", /turns.*ranges/i, "Turns mode pill tooltip must mention turns and ranges");

  // 9. Cross-terminal to-latest range must NOT be misclassified as historical by isViewingHistoricalTurn()
  const crossTurns = [
    { ...turns[0], id: 40, logical_turn: 4, terminal_id: "t2" },
    { ...turns[1], id: 20, logical_turn: 2, terminal_id: "t1" },
  ];
  panel.recentData = {
    ...panel.recentData,
    available_turns: crossTurns,
    turn: crossTurns[0],
    turn_range: { from_turn: crossTurns[1], to_turn: crossTurns[0], turn_count: 2, is_to_latest: true },
  };
  panel.setTurnRange(20, null, cx);
  assert.equal(panel.turnRangeToId, 40, "cross-terminal to-latest range pins concrete toTurnId");
  assert.equal(panel.isViewingHistoricalTurn(), false, "cross-terminal to-latest range must not be classified as historical");

  // 10. End-to-end Panel CL-scoped reviewed counts & Since reviewed via buildScopedTurnFileKeys() + turnCache
  const clReviewed = new Set(["turn:20\0ws-1\0Source/OtherCl.cpp"]);
  assert.equal(
    Recent.countReviewedForTurn(20, clReviewed, new Set(["ws-1\0Source/Combat.cpp"])),
    0,
    "reviewed file in another CL must not count toward filtered CL turn"
  );
  assert.equal(
    Recent.findSinceLastReviewedCandidate(turns, clReviewed, {
      clFilter: "100",
      scopedFileKeysByTurn: new Map([[20, new Set(["ws-1\0Source/Combat.cpp"])]]),
    }),
    null,
    "CL-filtered Since reviewed must not trigger from reviews in another CL"
  );
  // Render real Panel with active recentClFilter, seeded turnCache, open Turn Timeline, and openTurnPicker()
  panel.recentMode = "last-turn";
  panel.turnRangeFromId = null;
  panel.turnRangeToId = null;
  panel.recentTurnId = null;
  panel.recentClFilter = "100";
  panel.turnListOpen = true;
  panel.reviewedKeys = new Set(["turn:10\0ws-1\0Source/OtherCl.cpp"]);
  panel.recentData = {
    ...panel.recentData,
    available_turns: turns,
    turn: turns[0],
    turn_range: null,
    files: [mkFile(9)],
  };
  const cacheKey10 = panel.turnCacheKey(10);
  panel.turnCache.set(cacheKey10, {
    turn: turns[2],
    available_turns: turns,
    files: [{ ...mkFile(5), rel_path: "Source/Combat.cpp" }],
  });
  panel.rebuildRecent();
  tree = panel.render(cx);
  assert.equal(
    findNodeById(tree, "px-turn-since-reviewed"),
    null,
    "Panel render with active CL filter must not trigger Since reviewed from another CL's reviewed key"
  );
  env.overlays.length = 0;
  panel.openTurnPicker();
  assert.equal(env.overlays.length, 1, "openTurnPicker() must succeed under active recentClFilter");
  // Now mark Turn #1's CL#100 file reviewed (resolved via turnCache while Turn #3 is active) -> Since reviewed appears!
  panel.reviewedKeys.add("turn:10\0ws-1\0Source/Combat.cpp");
  tree = panel.render(cx);
  assert.ok(
    findNodeById(tree, "px-turn-since-reviewed"),
    "Panel buildScopedTurnFileKeys() must match turnCache entries using '|' delimiter and surface Since reviewed"
  );
  // Verify turnItemMenu Copy px recent command preserves active --cl filter
  env.overlays.length = 0;
  panel.turnItemMenu("turn:10");
  const copyCmdItem = env.overlays[0]?.props?.menu?.find((m) => m.label === "Copy px recent command");
  assert.ok(copyCmdItem?.text?.includes("--cl 100"), `expected --cl 100 in copied command, got: ${copyCmdItem?.text}`);

  // Verify hidden turnListOpen on 0-turn scope does not consume a silent Esc press (clears CL scope directly!)
  panel.recentData = { ...panel.recentData, available_turns: [], turn: null, turn_range: null, files: [] };
  panel.rebuildRecent();
  panel.select(null);
  panel.turnListOpen = true;
  panel.key({ key: "escape" }, cx);
  assert.equal(panel.turnListOpen, false, "hidden turnListOpen must clear on Esc");
  assert.equal(panel.recentClFilter, null, "single Esc with invisible timeline must fall through to clear CL scope");
  panel.recentClFilter = null;
  panel.turnListOpen = false;

  // 11. Failed fetchRecent while prior turn rows remain mounted surfaces visible #px-recent-error banner with Retry + Dismiss
  panel.recentData = {
    ...panel.recentData,
    available_turns: turns,
    turn: turns[0],
    turn_range: null,
    files: [mkFile(5)],
  };
  panel.rebuildRecent();
  panel.recentError = "turn #999 not found";
  tree = panel.render(cx);
  const recentErrBanner = findNodeById(tree, "px-recent-error");
  assert.ok(recentErrBanner, "recentError must render inline #px-recent-error banner even when prior turn rows remain mounted");
  assert.ok(collectNodeText(recentErrBanner).join(" ").includes("turn #999 not found"));
  assert.ok(findNodeById(tree, "px-recent-error-retry"), "expected Retry button on #px-recent-error banner");
  const dismissErrBtn = findNodeById(tree, "px-recent-error-dismiss");
  assert.ok(dismissErrBtn, "expected Dismiss button on #px-recent-error banner");
  dismissErrBtn._onClick({}, cx);
  assert.equal(panel.recentError, null, "dismissing #px-recent-error must clear recentError");
});

test("GPUI diff.js R3: Wide Diff toolbar uses scrollable controls container and deduplicates Range label alongside #pxd-turn-nav", async () => {
  const sharedState = new Map([
    ["perforce-sidecar.nav", {
      byHost: {
        "": {
          host: "",
          mode: "last-turn",
          total: 2,
          index: 0,
          canPrev: false,
          canNext: true,
          reviewed: false,
          reviewedCount: 0,
          turnLabel: "Turns #1–#3",
          isRange: true,
          isHistoricalTurn: false,
          canOlderTurn: true,
          canNewerTurn: false,
        },
      },
    }],
    ["perforce-sidecar.selection", {
      byHost: {
        "": {
          workspaceId: "ws-1",
          workspaceName: "ws-1",
          client: "client_ws_1",
          role: "worker",
          cl: "100",
          clKind: "feature",
          clDesc: "Combat polish",
          depot: "//depot/Game/Combat.cpp",
          rel: "Source/Combat.cpp",
          action: "edit",
          fileType: "text",
          isOpened: true,
          diffBasis: { fromTurn: 10, toTurn: 30, label: "Turns #1–#3" },
          basisMeta: { rangeTurnCount: 3, isToLatest: true, fromTurnLogical: 1, toTurnLogical: 3 },
          cwd: "/ws",
          on: null,
        },
      },
    }],
  ]);
  const diffEnv = loadDiffModule({
    sharedState,
    spaces: [{ id: "sp-1", active: true, folder: "/ws", tabs: [{ id: "t-1", active: true }] }],
    panes: [{ pane: "p-diff", tab: "t-1", mod: "perforce-sidecar" }],
    props: { view: "diff", space: "sp-1", on: null },
  });
  const cx = makeTestCx();
  const pane = new diffEnv.DiffPane();
  pane.init(cx);
  pane.render(cx);
  await cx.flush();
  const diffTree = pane.render(cx);
  assert.ok(findNodeById(diffTree, "pxd-toolbar-controls"), "expected scrollable #pxd-toolbar-controls wrapper");
  const basisBtn = findNodeById(diffTree, "pxd-basis-recent");
  assert.ok(basisBtn, "expected #pxd-basis-recent toggle");
  assert.equal(collectNodeText(basisBtn).join(" ").trim(), "Range", "pxd-basis-recent must deduplicate range label to 'Range' when #pxd-turn-nav shows Turns #1–#3");
  assert.match(basisBtn._tooltip ?? "", /Turns #1–#3/, "pxd-basis-recent tooltip must still include full range label");
  assert.match(collectNodeText(findNodeById(diffTree, "pxd-turn-nav")).join(" "), /Turns #1–#3/);

  // Stepping onto a 0-edit turn clears selection and renders a turn-specific empty prompt instead of generic text
  sharedState.set("perforce-sidecar.selection", { byHost: { "": null } });
  sharedState.set("perforce-sidecar.nav", {
    byHost: { "": { host: "", mode: "last-turn", total: 0, index: -1, turnLabel: "Turn #2", isRange: false, isHistoricalTurn: true, canOlderTurn: true, canNewerTurn: true } },
  });
  const emptyTurnTree = pane.render(cx);
  assert.ok(
    collectNodeText(emptyTurnTree).join(" ").includes("No changed files in Turn #2"),
    "Wide Diff empty prompt must explain 0-edit active turn instead of generic prompt"
  );
});

test("Tracking Marker: px.js, recent.js, panel.js Start/Reset/Clear lifecycle, Esc persistence, timeline Tracked badge, and Wide Diff parity", async () => {
  const now = Date.now();

  // 1. px.js: sendCheckpoint mark/clear-mark, fetchFileDiff --since-marker, makeDiffCacheKey cache-busting on Reset
  const execCalls = [];
  const pxEnv = loadPxModule({
    exec: async (cmd, args) => {
      execCalls.push({ cmd, args });
      return { code: 0, stdout: JSON.stringify({ recorded: true, event: args[args.indexOf("--event") + 1] ?? "ok", lines: [] }), stderr: "" };
    },
  });
  const ck1 = pxEnv.makeDiffCacheKey("", "ws-1", "//depot/Game/A.cpp", "Game/A.cpp", null, { sinceMarker: true, markerStartedAtMs: 1000 });
  const ck2 = pxEnv.makeDiffCacheKey("", "ws-1", "//depot/Game/A.cpp", "Game/A.cpp", null, { sinceMarker: true, markerStartedAtMs: 2000 });
  assert.notEqual(ck1, ck2, "Resetting tracking marker must produce a distinct diff cache key");
  await pxEnv.sendCheckpoint({ cwd: "/ws", on: null }, { event: "mark", workspace: "ws-1", label: "sprint" });
  assert.ok(execCalls[0].args.includes("--event") && execCalls[0].args.includes("mark"));
  assert.ok(execCalls[0].args.includes("--workspace") && execCalls[0].args.includes("ws-1"));
  assert.ok(execCalls[0].args.includes("--label") && execCalls[0].args.includes("sprint"));
  await pxEnv.sendCheckpoint({ cwd: "/ws", on: null }, { event: "clear-mark", allWorkspaces: true });
  assert.ok(execCalls[1].args.includes("clear-mark") && execCalls[1].args.includes("--all-workspaces"));
  await pxEnv.fetchFileDiff({ cwd: "/ws", on: null }, "ws-1", "//depot/Game/A.cpp", 1500, null, { sinceMarker: true, markerStartedAtMs: 1000, relPath: "Game/A.cpp" });
  assert.ok(execCalls[2].args.includes("--since-marker"), "fetchFileDiff must emit --since-marker");

  // 2. recent.js: marker labels, provenance, isTurnSinceMarker, and timeline badge
  assert.equal(Recent.MODE_LABELS.marker, "Tracked");
  assert.equal(Recent.formatBasisLabel("marker"), "Tracked");
  assert.equal(Recent.formatBasisLabel({ sinceMarker: true }), "Tracked");
  const markerProv = Recent.formatBasisProvenance({
    meta: { basis_label: "Tracked (marker_start)" },
    selBasis: { isMarker: true, markerTurnsSince: 3, label: "Tracked" },
    isOpened: true,
    showingRecent: true,
  });
  assert.equal(markerProv.shortLabel, "Marker snapshot");
  assert.equal(markerProv.comparisonText, "Tracking marker → Working copy (3 turns)");
  assert.equal(markerProv.isFallback, false);
  const markerObj = { workspace_id: "ws-1", workspace_name: "agent-combat", started_at_ms: now - 120_000, label: "", turns_since: 2, baseline_file_count: 2, active_workspace_count: 1 };
  assert.equal(Recent.isTurnSinceMarker({ started_at_ms: now - 60_000, ended_at_ms: now - 30_000, status: "done" }, markerObj), true);
  assert.equal(Recent.isTurnSinceMarker({ started_at_ms: now - 240_000, ended_at_ms: now - 180_000, status: "done" }, markerObj), false);
  assert.match(Recent.formatMarkerSummary(markerObj, now), /2 turns/);

  // 3. panel.js + diff.js: full Start -> edit -> Esc (preserves marker!) -> Turns timeline badge -> Reset -> Clear flow
  const turns = [
    { id: 30, logical_turn: 3, status: "done", is_live: false, file_count: 1, added_total: 4, deleted_total: 0, cl_number: "100", agent_name: "claude", terminal_id: "t1", started_at_ms: now - 60_000, ended_at_ms: now - 20_000, materialized_at_ms: now - 15_000, files_preview: ["Combat.cpp"] },
    { id: 10, logical_turn: 1, status: "done", is_live: false, file_count: 1, added_total: 2, deleted_total: 0, cl_number: "100", agent_name: "claude", terminal_id: "t1", started_at_ms: now - 300_000, ended_at_ms: now - 240_000, materialized_at_ms: now - 230_000, files_preview: ["Old.cpp"] },
  ];
  let activeMarker = null;
  let markerFiles = [];
  const checkpointCalls = [];
  const sharedState = new Map();
  const env = loadPanelModule({
    sharedState,
    spaces: [{ id: "sp-1", active: true, folder: "/work/ws-1", tabs: [{ id: "t-1", active: true }] }],
    panes: [{ pane: "p1", tab: "t-1", cwd: "/work/ws-1", terminal: "t1" }],
    terminals: [{ id: "t1", agent: "claude", status: "done", turn: 3, cwd: "/work/ws-1" }],
    fetchTree: async () => ({
      generated_at: new Date(now).toISOString(),
      cached: false,
      workspaces: [{
        workspace_id: "ws-1", name: "agent-combat", p4client: "dev_combat", role: "worker",
        root_path: "/work/ws-1", opened_total: 1,
        changelists: [{
          change: "100", cl_number: 100, description: "Combat", status: "pending", shelved: false, shelved_count: 0,
          files: [{ depot_path: "//depot/Game/Combat.cpp", rel_path: "Game/Combat.cpp", action: "edit", file_type: "text", have_rev: 1, head_rev: 1 }],
        }],
      }],
      active_overlaps: [],
      pending_approvals: [],
    }),
    sendCheckpoint: async (_target, opts) => {
      checkpointCalls.push(opts);
      if (opts.event === "mark") {
        const started = activeMarker ? activeMarker.started_at_ms + 50_000 : now - 120_000;
        activeMarker = {
          workspace_id: "ws-1", workspace_name: "agent-combat", started_at_ms: started,
          label: opts.label || "", anchor_turn_id: 10, anchor_logical_turn: 1,
          turns_since: markerFiles.length > 0 ? 1 : 0, baseline_file_count: 1, active_workspace_count: 1,
        };
        return { recorded: true, event: "mark", workspace_id: "ws-1", workspace_count: 1, files_snapshotted: 1, marker: activeMarker };
      }
      if (opts.event === "clear-mark") {
        activeMarker = null;
        markerFiles = [];
        return { recorded: true, event: "clear-mark", cleared: true, cleared_count: 1 };
      }
      return { recorded: true };
    },
    fetchRecent: async (_target, opts) => {
      if (opts.window === "marker") {
        return {
          generated_at: new Date(now).toISOString(),
          window: "marker",
          effective_window: "marker",
          fallback_note: activeMarker ? null : "No active tracking marker",
          workspace_id: "ws-1",
          workspace_name: "agent-combat",
          turn: null,
          turn_range: null,
          tracking_marker: activeMarker,
          available_turns: turns,
          available_cls: [],
          files: activeMarker ? markerFiles : [],
        };
      }
      return {
        generated_at: new Date(now).toISOString(),
        window: "last-turn",
        effective_window: "last-turn",
        fallback_note: null,
        workspace_id: "ws-1",
        workspace_name: "agent-combat",
        turn: turns[0],
        turn_range: null,
        tracking_marker: activeMarker,
        available_turns: turns,
        available_cls: [],
        files: [],
      };
    },
  });

  const cx = makeTestCx();
  cx.trackSpawns = false;
  const panel = new env.Panel();
  panel.init(cx);
  cx.trackSpawns = true;
  panel.tick(cx, false);
  await cx.flush();

  // Initially inactive: mode strip displays #px-track-start ("Track")
  let tree = panel.render(cx);
  const startBtn = findNodeById(tree, "px-track-start");
  assert.ok(startBtn, "expected #px-track-start button when no tracking marker is active");
  startBtn._onClick({}, cx);
  await cx.flush();
  assert.equal(checkpointCalls.at(-1).event, "mark");
  assert.equal(panel.recentMode, "marker");

  // Reassuring empty state right after Start + #px-track-bar with Reset & Clear
  tree = panel.render(cx);
  assert.ok(findNodeById(tree, "px-track-bar"), "expected #px-track-bar in marker mode");
  assert.ok(findNodeById(tree, "px-track-reset"), "expected #px-track-reset button");
  assert.ok(findNodeById(tree, "px-track-clear"), "expected #px-track-clear button");
  assert.ok(collectNodeText(tree).join(" ").includes("no file changes yet"));

  // Simulate post-marker file edit -> refresh -> Wide Diff sync shows #pxd-marker-badge + Marker snapshot!
  markerFiles = [{
    workspace_id: "ws-1", workspace_name: "agent-combat", p4client: "dev_combat",
    depot_path: "//depot/Game/Combat.cpp", rel_path: "Game/Combat.cpp", action: "edit",
    cl: "100", is_opened: true, is_binary: false, added: 3, deleted: 0,
    modified_at_ms: now - 5_000, baseline_source: "marker_start",
    diff: { lines: ["@@ -1,1 +1,4 @@", " int a = 1;", "+int m1 = 2;"], truncated: false, note: null, diff_basis: "marker", basis_label: "Tracked (marker_start)" },
  }];
  activeMarker = { ...activeMarker, turns_since: 1 };
  panel.refreshRecent(cx, true);
  await cx.flush();
  assert.equal(panel.recentRows.length, 1);
  const availBasis = panel.availableRecentBasis(panel.recentRows[0]);
  assert.equal(availBasis.sinceMarker, true);

  const diffEnv = loadDiffModule({
    sharedState,
    spaces: [{ id: "sp-1", active: true, folder: "/work/ws-1", tabs: [{ id: "t-1", active: true }] }],
    panes: [{ pane: "p-diff", tab: "t-1", mod: "perforce-sidecar" }],
    props: { view: "diff", space: "sp-1", on: null },
  });
  const diffPane = new diffEnv.DiffPane();
  diffPane.init(cx);
  diffPane.render(cx);
  await cx.flush();
  const diffTree = diffPane.render(cx);
  assert.ok(findNodeById(diffTree, "pxd-marker-badge"), "Wide Diff Pane must show #pxd-marker-badge in marker mode");
  assert.match(collectNodeText(findNodeById(diffTree, "pxd-marker-badge")).join(" "), /Tracked · 1 turn/);
  assert.equal(collectNodeText(findNodeById(diffTree, "pxd-provenance")).join(""), "Marker snapshot");

  // Esc unwinds diff -> returns to All CLs WITHOUT clearing the active tracking marker!
  panel.key({ key: "escape" }, cx); // close diff
  panel.key({ key: "escape" }, cx); // exit marker -> All CLs
  await cx.flush();
  assert.equal(panel.recentMode, "all");
  assert.ok(panel.activeTrackingMarker(), "Esc must NEVER destroy an active tracking marker");
  tree = panel.render(cx);
  assert.ok(findNodeById(tree, "px-mode-marker"), "Active Tracked mode pill must stay visible in All CLs");

  // In Turns mode with inline timeline open, post-marker Turn #3 gets 'Tracked' badge while pre-marker Turn #1 does not
  panel.setRecentMode("last-turn", cx);
  await cx.flush();
  panel.turnListOpen = true;
  tree = panel.render(cx);
  const turnVlist = findAllNodes(tree, (n) => n._tag === "v_virtual_list" && n._id === "px-turn-list")[0];
  const renderedRows = turnVlist._renderRange({ start: 0, end: 2 });
  assert.ok(collectNodeText(renderedRows[0]).join(" ").includes("Tracked"), "post-marker turn must show Tracked badge in Turn Timeline");
  assert.equal(collectNodeText(renderedRows[1]).join(" ").includes("Tracked"), false, "pre-marker turn must not show Tracked badge");

  // Press `m` -> jumps back to Tracked view; click Reset -> sends mark; press `M` (Shift+m) -> clears marker & returns to Turns!
  panel.key({ key: "m" }, cx);
  await cx.flush();
  assert.equal(panel.recentMode, "marker");

  const prevStartMs = activeMarker.started_at_ms;
  tree = panel.render(cx);
  findNodeById(tree, "px-track-reset")._onClick({}, cx);
  await cx.flush();
  assert.ok(activeMarker.started_at_ms > prevStartMs, "Reset must advance marker started_at_ms");

  panel.key({ key: "M" }, cx);
  await cx.flush();
  assert.equal(checkpointCalls.at(-1).event, "clear-mark");
  assert.equal(panel.activeTrackingMarker(), null);
  assert.equal(panel.recentMode, "last-turn", "Clearing active marker while viewing Tracked mode must return to Turns");

  // 4. Regression: revisiting cached historical Turn #1 in turnCache MUST NOT resurrect cleared marker or hide active marker
  const cacheKey10 = panel.turnCacheKey(10);
  panel.turnCache.set(cacheKey10, {
    _scopeSig: panel.recentScopeSig(),
    turn: turns[1],
    available_turns: turns,
    available_cls: [],
    tracking_marker: { workspace_id: "ws-1", workspace_name: "agent-combat", started_at_ms: now - 99_000, label: "stale", turns_since: 1, baseline_file_count: 1, active_workspace_count: 1 },
    files: [],
  });
  panel.selectTurnById(10, cx);
  assert.equal(panel.activeTrackingMarker(), null, "cached historical turn must NEVER resurrect a cleared tracking marker");
  assert.equal(panel.recentData.tracking_marker, null, "merged cached payload must reflect live cleared marker state");

  // 5. Regression: switching into rolling 15m window preserves active trackingMarker with zero pill flicker
  panel.startTrackingMarker(cx);
  await cx.flush();
  assert.ok(panel.activeTrackingMarker());
  panel.setRecentMode("15m", cx);
  assert.ok(panel.activeTrackingMarker(), "switching to rolling 15m window must preserve activeTrackingMarker while fetch is in flight");
  tree = panel.render(cx);
  assert.ok(findNodeById(tree, "px-mode-marker"), "Tracked pill must not flicker back to Track while switching to rolling 15m");
  await cx.flush();

  // 6. Regression: background poll in marker mode refreshes inline diff when file edited manually on disk
  panel.setRecentMode("marker", cx);
  await cx.flush();
  markerFiles = [{
    workspace_id: "ws-1", workspace_name: "agent-combat", p4client: "dev_combat",
    depot_path: "//depot/Game/Combat.cpp", rel_path: "Game/Combat.cpp", action: "edit",
    cl: "100", is_opened: true, is_binary: false, added: 1, deleted: 0,
    modified_at_ms: now - 2_000, baseline_source: "marker_start",
    diff: { lines: ["@@ -1,1 +1,2 @@", " int a = 1;", "+int manual_v1 = 1;"], truncated: false, note: null, diff_basis: "marker", basis_label: "Tracked (marker_start)" },
  }];
  panel.refreshRecent(cx, true);
  await cx.flush();
  assert.ok(panel.diff.rows.some((r) => r.text?.includes("manual_v1")));
  // Now file changes on disk and background poll (force=false) returns updated inline diff under same marker started_at_ms
  markerFiles = [{
    ...markerFiles[0],
    added: 2,
    diff: { lines: ["@@ -1,1 +1,3 @@", " int a = 1;", "+int manual_v1 = 1;", "+int manual_v2 = 2;"], truncated: false, note: null, diff_basis: "marker", basis_label: "Tracked (marker_start)" },
  }];
  panel.refreshRecent(cx, false);
  await cx.flush();
  assert.ok(panel.diff.rows.some((r) => r.text?.includes("manual_v2")), "background poll in marker mode must refresh inline diff on manual disk edits");

  // 7. Regression: multi-workspace Auto scope without latched agent clears ALL workspaces (allWorkspaces: true)
  panel.tree = {
    ...panel.tree,
    workspaces: [
      panel.tree.workspaces[0],
      { workspace_id: "ws-2", name: "agent-tools", p4client: "dev_tools", role: "worker", root_path: "/work/ws-2", opened_total: 0, changelists: [] },
    ],
  };
  panel.activeAgent = null;
  panel.activeWsId = null;
  panel.recentWsScope = null;
  panel.clearTrackingMarker(cx);
  await cx.flush();
  assert.equal(checkpointCalls.at(-1).event, "clear-mark");
  assert.equal(checkpointCalls.at(-1).allWorkspaces, true, "multi-ws Auto clear with no latched workspace must pass allWorkspaces: true");
});

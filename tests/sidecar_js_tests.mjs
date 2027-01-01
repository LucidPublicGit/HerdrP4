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
  diffWidth,
  splitDiffWidth,
  palette,
  statRatio,
} from "../herdr-mod/mods/perforce-sidecar/diff-engine.js";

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
  const jsFiles = ["panel.js", "diff.js", "px.js"];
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
    referencedIcons.size >= 10,
    `expected at least 10 icon references, found ${referencedIcons.size}`
  );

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
    ["panel.js:renderAlertItem", extractBraceBlock(panelSrc, /\bconst\s+renderAlertItem\s*=\s*\([^)]*\)\s*=>\s*\{/, "panel.js:renderAlertItem")],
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
  const allowedSubcommands = new Set(["tree", "file-diff", "review"]);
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

  assert.equal(execCount, 3, "expected exactly 3 read-only exec(\"px\", ...) call sites in px.js");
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
  const mainSrc = fs.readFileSync(path.join(MOD_DIR, "main.js"), "utf8");

  for (const [name, src] of [["panel.js", panelSrc], ["diff.js", diffSrc]]) {
    assert.equal(src.includes(".catch(() => {})"), false, `${name} must not silently swallow errors`);
    assert.equal(
      src.includes(".absolute().bottom(0)"),
      false,
      `${name} must not render an absolute bottom overlay over the diff viewport`
    );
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

function loadPxModule(herdrEnv = {}) {
  const src = fs.readFileSync(path.join(MOD_DIR, "px.js"), "utf8");
  const stripped = src
    .replace(/^import\s+[\s\S]*?from\s+["'][^"']+["'];\s*$/gm, "")
    .replace(/^export\s*\{[\s\S]*?\};\s*$/gm, "")
    .replace(/^export\s+(?:async\s+)?function\s+/gm, (m) => m.replace(/^export\s+/, ""))
    .replace(/^export\s+const\s+/gm, "const ");

  const mockEnv = {
    div: () => ({}),
    h_flex: () => ({}),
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

  const wrapped = `${stripped}\n;({ MOD, SELECTION, icon, isBinary, explain, hostKey, pathUnder, spaceCwds, activeTarget, fetchTree, fetchFileDiff, launchReview, buildUnifiedRows, buildSplitRows, diffWidth, splitDiffWidth, palette });`;
  return vm.runInNewContext(wrapped, mockEnv, { filename: "px.js" });
}

function loadPanelModule(opts = {}) {
  const src = fs.readFileSync(path.join(MOD_DIR, "panel.js"), "utf8");
  const stripped = src
    .replace(/^import\s+[\s\S]*?from\s+["'][^"']+["'];\s*$/gm, "")
    .replace(/^export\s+function\s+/gm, "function ")
    .replace(/^export\s+class\s+/gm, "class ");

  const sharedState = opts.sharedState ?? new Map();
  const storage = opts.storage ?? new Map();
  const diffLoads = [];
  const treeFetches = [];
  let spaceList = opts.spaces ?? [{ id: "sp-1", active: true, folder: "/tmp/p1", tabs: [{ id: "t-1", active: true }] }];
  let paneList = opts.panes ?? [];
  let focusedState = opts.focused ?? null;
  let layoutState = opts.layout ?? { id: "perforce-sidecar", type: "block", content: { mod: "perforce-sidecar" } };
  let windowState = opts.window ?? { active: true };

  const pxReal = loadPxModule({
    spaces: () => spaceList,
    panes: () => paneList,
    focused: () => focusedState,
  });

  const mockEnv = {
    div: () => ({}),
    svg: () => ({}),
    v_flex: () => ({}),
    h_flex: () => ({}),
    Scrollbar: {},
    v_virtual_list: () => ({}),
    VirtualListScrollHandle: {
      new: () => ({ scrolledTo: [], scroll_to_item(idx, align) { this.scrolledTo.push({ idx, align }); } }),
    },
    spaces: () => spaceList,
    panes: () => paneList,
    focused: () => focusedState,
    layout: () => layoutState,
    window: () => windowState,
    theme: () => ({}),
    settings: () => ({}),
    run: () => {},
    shared: (k) => sharedState.get(k),
    setShared: (k, v) => sharedState.set(k, v),
    openOverlay: () => {},
    closeOverlay: () => {},
    props: () => ({}),
    nextCommand: () => new Promise(() => {}),
    PX: {
      ...pxReal,
      fetchTree: async (target, cached) => {
        treeFetches.push({ target, cached });
        if (opts.fetchTree) return opts.fetchTree(target, cached);
        return { workspaces: [], active_overlaps: [], pending_approvals: [] };
      },
      fetchFileDiff: async (target, wsId, depot) => {
        diffLoads.push({ target, wsId, depot });
        return { lines: ["@@ -1,1 +1,2 @@", "+ok"], added: 1, deleted: 0, is_binary: false };
      },
    },
    localStorage: {
      getItem: (k) => (storage.has(k) ? storage.get(k) : null),
      setItem: (k, v) => storage.set(k, String(v)),
    },
    console,
  };

  const wrapped = `${stripped}\n;({ clKind, Panel });`;
  const exports = vm.runInNewContext(wrapped, mockEnv, { filename: "panel.js" });
  return {
    ...exports,
    sharedState,
    storage,
    diffLoads,
    treeFetches,
    setSpaces: (next) => { spaceList = next; },
    setPanes: (next) => { paneList = next; },
    setFocused: (next) => { focusedState = next; },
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
  const storage = opts.storage ?? new Map();
  let spaceList = opts.spaces ?? [{ id: "sp-1", active: true, tabs: [{ id: "t-1", active: true }] }];
  let paneProps = opts.props ?? { view: "diff", space: "sp-1" };

  const pxReal = loadPxModule({ spaces: () => spaceList });

  const mockEnv = {
    div: () => ({}),
    svg: () => ({}),
    v_flex: () => ({}),
    h_flex: () => ({}),
    Scrollbar: {},
    v_virtual_list: () => ({}),
    VirtualListScrollHandle: {
      new: () => ({ scrolledTo: [], scroll_to_item(idx, align) { this.scrolledTo.push({ idx, align }); } }),
    },
    spaces: () => spaceList,
    panes: () => [],
    theme: () => ({}),
    settings: () => ({}),
    window: () => ({ active: true }),
    shared: (k) => sharedState.get(k),
    setShared: (k, v) => sharedState.set(k, v),
    props: () => paneProps,
    PX: pxReal,
    localStorage: {
      getItem: (k) => (storage.has(k) ? storage.get(k) : null),
      setItem: (k, v) => storage.set(k, String(v)),
    },
    console,
  };

  const wrapped = `${stripped}\n;({ DiffPane });`;
  const exports = vm.runInNewContext(wrapped, mockEnv, { filename: "diff.js" });
  return {
    ...exports,
    sharedState,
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

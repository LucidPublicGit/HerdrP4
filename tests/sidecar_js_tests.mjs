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
  for (const k of ["--bg", "--surf-1", "--surf-2", "--fg", "--mut", "--wrn", "--wrn-bg", "--acc", "--acc-bg", "--purp", "--purp-bg", "--syn-kw", "--syn-type", "--syn-str", "--syn-num", "--syn-cmt", "--syn-fn", "--syn-pre"]) {
    if (!(k in lightCvdOverrides)) lightCvd[k] = light[k];
  }

  assert.notEqual(dark["--syn-kw"].toLowerCase(), dark["--err"].toLowerCase());
  assert.notEqual(light["--syn-kw"].toLowerCase(), light["--err"].toLowerCase());
  assert.ok(contrastRatio(light["--mut"], light["--surf-2"]) >= 4.5, "light --mut on --surf-2 must be >= 4.5:1");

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
  }
});

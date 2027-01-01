// Zero-dependency pure JS diff engine: hunk parsing, bounded LCS intra-line word diff,
// lightweight single-pass syntax highlighter, unified & split row builders, and perceptual diff palettes.
// Strictly pure ES module — zero gpui-kit / gpui-base / herdr imports.

const MAX_LINE_LEN = 4000;
const WORD_DIFF_MAX_LEN = 400;
const WORD_DIFF_MAX_PRODUCT = 60_000;
const PAIR_MAX_RUN = 80;
const PAIR_MIN_SIMILARITY = 0.15;

export function cleanLine(line) {
  const s = String(line ?? "").replace(/\t/g, "    ");
  return s.length > MAX_LINE_LEN ? s.slice(0, MAX_LINE_LEN) + "… (line truncated)" : s;
}

export function parseHunkHeader(line) {
  const raw = String(line ?? "");
  const m = /^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@(?:\s*(.*))?$/.exec(raw);
  if (!m) return null;
  const oldStart = Number(m[1]);
  const oldCount = m[2] !== undefined ? Number(m[2]) : 1;
  const newStart = Number(m[3]);
  const newCount = m[4] !== undefined ? Number(m[4]) : 1;
  const context = (m[5] ?? "").trim();

  let label;
  if (newCount === 0) {
    const oldEnd = oldStart + Math.max(0, oldCount - 1);
    label = oldCount > 1 ? `Lines ${oldStart}–${oldEnd}` : `Line ${oldStart}`;
  } else {
    const newEnd = newStart + Math.max(0, newCount - 1);
    label = newCount > 1 ? `Lines ${newStart}–${newEnd}` : `Line ${newStart}`;
  }

  return { oldStart, oldCount, newStart, newCount, context, raw, label };
}

function mergeChangedSpans(spans) {
  const out = [];
  for (const s of spans) {
    if (!s.text) continue;
    const prev = out[out.length - 1];
    if (prev && prev.changed === s.changed) prev.text += s.text;
    else out.push({ text: s.text, changed: s.changed });
  }
  return out;
}

const WORD_TOKEN_RE = /[A-Za-z0-9_]+|[ \t]+|[^\sA-Za-z0-9_]|\s/gu;

export function computeWordDiff(oldText, newText) {
  const aStr = String(oldText ?? "");
  const bStr = String(newText ?? "");
  if (aStr === bStr) {
    const same = aStr ? [{ text: aStr, changed: false }] : [];
    return { oldSpans: same, newSpans: same.map((s) => ({ ...s })) };
  }
  if (!aStr) return { oldSpans: [], newSpans: [{ text: bStr, changed: true }] };
  if (!bStr) return { oldSpans: [{ text: aStr, changed: true }], newSpans: [] };

  if (aStr.length > WORD_DIFF_MAX_LEN || bStr.length > WORD_DIFF_MAX_LEN) {
    return {
      oldSpans: [{ text: aStr, changed: true }],
      newSpans: [{ text: bStr, changed: true }],
    };
  }

  const aAll = aStr.match(WORD_TOKEN_RE) ?? [];
  const bAll = bStr.match(WORD_TOKEN_RE) ?? [];

  // Trim identical leading/trailing tokens to shrink the LCS table.
  let prefix = 0;
  const minLen = Math.min(aAll.length, bAll.length);
  while (prefix < minLen && aAll[prefix] === bAll[prefix]) prefix++;

  let suffix = 0;
  while (
    suffix < minLen - prefix &&
    aAll[aAll.length - 1 - suffix] === bAll[bAll.length - 1 - suffix]
  ) {
    suffix++;
  }

  const a = aAll.slice(prefix, aAll.length - suffix);
  const b = bAll.slice(prefix, bAll.length - suffix);
  const m = a.length;
  const n = b.length;

  if (m * n > WORD_DIFF_MAX_PRODUCT) {
    return {
      oldSpans: [{ text: aStr, changed: true }],
      newSpans: [{ text: bStr, changed: true }],
    };
  }

  const oldSpans = [];
  const newSpans = [];

  if (prefix > 0) {
    const pre = aAll.slice(0, prefix).join("");
    oldSpans.push({ text: pre, changed: false });
    newSpans.push({ text: pre, changed: false });
  }

  if (m === 0) {
    if (n > 0) newSpans.push({ text: b.join(""), changed: true });
  } else if (n === 0) {
    oldSpans.push({ text: a.join(""), changed: true });
  } else {
    // Bottom-up LCS table so forward reconstruction needs no reversal.
    const cols = n + 1;
    const dp = new Uint16Array((m + 1) * cols);
    for (let i = m - 1; i >= 0; i--) {
      const row = i * cols;
      const nextRow = (i + 1) * cols;
      for (let j = n - 1; j >= 0; j--) {
        if (a[i] === b[j]) {
          dp[row + j] = dp[nextRow + j + 1] + 1;
        } else {
          const down = dp[nextRow + j];
          const right = dp[row + j + 1];
          dp[row + j] = down >= right ? down : right;
        }
      }
    }

    let i = 0;
    let j = 0;
    while (i < m && j < n) {
      if (a[i] === b[j]) {
        oldSpans.push({ text: a[i], changed: false });
        newSpans.push({ text: b[j], changed: false });
        i++;
        j++;
      } else if (dp[(i + 1) * cols + j] >= dp[i * cols + j + 1]) {
        oldSpans.push({ text: a[i], changed: true });
        i++;
      } else {
        newSpans.push({ text: b[j], changed: true });
        j++;
      }
    }
    while (i < m) oldSpans.push({ text: a[i++], changed: true });
    while (j < n) newSpans.push({ text: b[j++], changed: true });
  }

  if (suffix > 0) {
    const suf = aAll.slice(aAll.length - suffix).join("");
    oldSpans.push({ text: suf, changed: false });
    newSpans.push({ text: suf, changed: false });
  }

  return {
    oldSpans: mergeChangedSpans(oldSpans),
    newSpans: mergeChangedSpans(newSpans),
  };
}

const EXT_LANG = {
  c: "cpp", cc: "cpp", cpp: "cpp", cxx: "cpp", h: "cpp", hpp: "cpp", inl: "cpp", cs: "cpp", hlsl: "cpp",
  rs: "rust",
  js: "js", mjs: "js", cjs: "js", jsx: "js", ts: "js", tsx: "js",
  py: "python",
  json: "json",
  ini: "config", toml: "config", cfg: "config", yaml: "config", yml: "config",
  sh: "shell", bash: "shell", zsh: "shell", ps1: "shell",
};

export function detectLanguage(filePath) {
  if (!filePath) return "plain";
  const clean = String(filePath).replace(/[#@][^/\\]*$/, "");
  const base = clean.split(/[/\\]/).pop() ?? "";
  const dot = base.lastIndexOf(".");
  if (dot <= 0 || dot === base.length - 1) return "plain";
  const ext = base.slice(dot + 1).toLowerCase();
  return EXT_LANG[ext] ?? "plain";
}

const KW = {
  cpp: new Set([
    "alignas", "alignof", "and", "asm", "auto", "break", "case", "catch", "class", "const",
    "const_cast", "consteval", "constexpr", "constinit", "continue", "co_await", "co_return",
    "co_yield", "decltype", "default", "delete", "do", "dynamic_cast", "else", "enum", "explicit",
    "export", "extern", "false", "final", "for", "friend", "goto", "if", "inline", "mutable",
    "namespace", "new", "noexcept", "not", "nullptr", "operator", "or", "override", "private",
    "protected", "public", "reinterpret_cast", "return", "sizeof", "static", "static_assert",
    "static_cast", "struct", "switch", "template", "this", "throw", "true", "try", "typedef",
    "typeid", "typename", "union", "using", "virtual", "volatile", "while",
    // C# / HLSL keywords sharing the cpp bucket
    "abstract", "as", "async", "await", "base", "checked", "foreach", "in", "interface",
    "internal", "is", "lock", "null", "out", "params", "readonly", "ref", "sealed", "var",
    "cbuffer", "discard", "register", "uniform",
  ]),
  rust: new Set([
    "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum",
    "extern", "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move",
    "mut", "pub", "ref", "return", "self", "Self", "static", "struct", "super", "trait", "true",
    "type", "unsafe", "use", "where", "while",
  ]),
  js: new Set([
    "as", "async", "await", "break", "case", "catch", "class", "const", "continue", "debugger",
    "default", "delete", "do", "else", "enum", "export", "extends", "false", "finally", "for",
    "from", "function", "get", "if", "implements", "import", "in", "instanceof", "interface",
    "let", "new", "null", "of", "package", "private", "protected", "public", "readonly", "return",
    "set", "static", "super", "switch", "this", "throw", "true", "try", "type", "typeof",
    "undefined", "var", "void", "while", "with", "yield",
  ]),
  python: new Set([
    "and", "as", "assert", "async", "await", "break", "class", "continue", "def", "del", "elif",
    "else", "except", "False", "finally", "for", "from", "global", "if", "import", "in", "is",
    "lambda", "match", "None", "nonlocal", "not", "or", "pass", "raise", "return", "True", "try",
    "while", "with", "yield",
  ]),
  json: new Set(["true", "false", "null"]),
  config: new Set(["true", "false", "yes", "no", "on", "off", "null", "True", "False"]),
  shell: new Set([
    "case", "do", "done", "elif", "else", "esac", "export", "fi", "for", "function", "if", "in",
    "local", "readonly", "return", "select", "set", "shift", "then", "unset", "until", "while",
    "param", "foreach", "switch", "try", "catch", "finally",
  ]),
};

const TYPES = {
  cpp: new Set([
    "bool", "char", "char8_t", "char16_t", "char32_t", "double", "float", "int", "long", "short",
    "signed", "unsigned", "void", "wchar_t", "size_t", "ptrdiff_t", "int8_t", "int16_t", "int32_t",
    "int64_t", "uint8_t", "uint16_t", "uint32_t", "uint64_t", "int8", "int16", "int32", "int64",
    "uint8", "uint16", "uint32", "uint64", "string", "wstring", "vector", "map", "set", "span",
    "unique_ptr", "shared_ptr", "weak_ptr", "optional", "variant", "float2", "float3", "float4",
    "float4x4", "half", "half2", "half3", "half4", "Texture2D", "SamplerState",
    // Unreal Engine core types
    "TArray", "TMap", "TSet", "TQueue", "TPair", "TTuple", "TFunction", "TFunctionRef",
    "TSharedPtr", "TSharedRef", "TWeakPtr", "TUniquePtr", "TObjectPtr", "TWeakObjectPtr",
    "TSoftObjectPtr", "TSubclassOf", "TOptional", "FString", "FName", "FText", "FVector",
    "FVector2D", "FVector4", "FRotator", "FQuat", "FTransform", "FMatrix", "FColor",
    "FLinearColor", "FBox", "FGuid", "UObject", "UClass", "UWorld", "AActor", "APawn",
    "ACharacter", "APlayerController", "UActorComponent", "USceneComponent", "UPrimitiveComponent",
  ]),
  rust: new Set([
    "bool", "char", "str", "i8", "i16", "i32", "i64", "i128", "isize", "u8", "u16", "u32", "u64",
    "u128", "usize", "f32", "f64", "String", "Vec", "Option", "Result", "Box", "Rc", "Arc",
    "HashMap", "HashSet", "BTreeMap", "BTreeSet", "Path", "PathBuf", "Cow", "Pin", "Future",
  ]),
  js: new Set([
    "any", "bigint", "boolean", "never", "number", "object", "string", "symbol", "unknown",
    "Array", "Date", "Error", "Map", "Promise", "RegExp", "Set", "WeakMap", "WeakSet",
    "Uint8Array", "Uint16Array", "Int32Array", "Float32Array", "Record", "Partial", "Required",
  ]),
  python: new Set([
    "bool", "bytes", "bytearray", "complex", "dict", "float", "frozenset", "int", "list",
    "object", "range", "set", "str", "tuple", "type", "Any", "Callable", "Dict", "Iterable",
    "List", "Mapping", "Optional", "Sequence", "Set", "Tuple", "Union",
  ]),
};

const PRE_MACROS = {
  cpp: new Set([
    "UCLASS", "UPROPERTY", "UFUNCTION", "USTRUCT", "UENUM", "UINTERFACE", "UMETA", "UPARAM",
    "GENERATED_BODY", "GENERATED_UCLASS_BODY", "GENERATED_USTRUCT_BODY", "UE_LOG", "TEXT",
    "LOCTEXT", "NSLOCTEXT", "DECLARE_LOG_CATEGORY_EXTERN", "DEFINE_LOG_CATEGORY",
    "DECLARE_DYNAMIC_MULTICAST_DELEGATE", "DECLARE_DELEGATE", "IMPLEMENT_MODULE",
  ]),
};

const isIdentStart = (ch) =>
  (ch >= "A" && ch <= "Z") || (ch >= "a" && ch <= "z") || ch === "_";
const isIdentChar = (ch) =>
  isIdentStart(ch) || (ch >= "0" && ch <= "9");
const isDigit = (ch) => ch >= "0" && ch <= "9";
const isHex = (ch) =>
  isDigit(ch) || (ch >= "a" && ch <= "f") || (ch >= "A" && ch <= "F") || ch === "_";

function pushTok(out, text, token) {
  if (!text) return;
  const prev = out[out.length - 1];
  if (prev && prev.token === token) prev.text += text;
  else out.push({ text, token });
}

function scanQuoted(text, start, quote) {
  let i = start + 1;
  while (i < text.length) {
    const ch = text[i];
    if (ch === "\\") {
      i += i + 1 < text.length ? 2 : 1;
      continue;
    }
    if (ch === quote) return i + 1;
    i++;
  }
  return text.length;
}

function scanRustChar(text, start) {
  if (start + 2 >= text.length) return -1;
  let i = start + 1;
  if (text[i] === "\\") {
    i += 2;
    while (i < text.length && text[i] !== "'" && i - start <= 12) i++;
  } else {
    i += 1;
  }
  return i < text.length && text[i] === "'" ? i + 1 : -1;
}

function scanNumber(text, start) {
  let i = start;
  if (text[i] === "0" && i + 1 < text.length) {
    const nx = text[i + 1];
    if (nx === "x" || nx === "X") {
      i += 2;
      while (i < text.length && isHex(text[i])) i++;
      while (i < text.length && /[uUlLfF]/.test(text[i])) i++;
      return i;
    }
    if (nx === "b" || nx === "B" || nx === "o" || nx === "O") {
      i += 2;
      while (i < text.length && (isDigit(text[i]) || text[i] === "_")) i++;
      while (i < text.length && /[uUlL]/.test(text[i])) i++;
      return i;
    }
  }
  while (i < text.length && (isDigit(text[i]) || text[i] === "_")) i++;
  if (i < text.length && text[i] === "." && i + 1 < text.length && isDigit(text[i + 1])) {
    i++;
    while (i < text.length && (isDigit(text[i]) || text[i] === "_")) i++;
  }
  if (i < text.length && (text[i] === "e" || text[i] === "E")) {
    let j = i + 1;
    if (j < text.length && (text[j] === "+" || text[j] === "-")) j++;
    if (j < text.length && isDigit(text[j])) {
      i = j + 1;
      while (i < text.length && (isDigit(text[i]) || text[i] === "_")) i++;
    }
  }
  while (i < text.length && /[fFuUlL]/.test(text[i])) i++;
  return i;
}

function nextNonSpace(text, start) {
  let i = start;
  while (i < text.length && (text[i] === " " || text[i] === "\t")) i++;
  return i < text.length ? text[i] : "";
}

export function tokenizeCode(text, lang = "plain") {
  const s = String(text ?? "");
  if (!s) return [];
  if (!lang || lang === "plain") return [{ text: s, token: "plain" }];

  const out = [];
  const n = s.length;
  const kwSet = KW[lang];
  const typeSet = TYPES[lang];
  const preSet = PRE_MACROS[lang];
  const hasCComments = lang === "cpp" || lang === "rust" || lang === "js";
  const hasHashComments = lang === "python" || lang === "shell" || lang === "config";

  let i = 0;
  let seenNonWs = false;

  while (i < n) {
    const ch = s[i];

    // Whitespace
    if (ch === " " || ch === "\t" || ch === "\r" || ch === "\n") {
      let j = i + 1;
      while (j < n && (s[j] === " " || s[j] === "\t")) j++;
      pushTok(out, s.slice(i, j), "plain");
      i = j;
      continue;
    }

    // Config section header: [section.name] at line start
    if (lang === "config" && !seenNonWs && ch === "[") {
      const end = s.indexOf("]", i + 1);
      if (end > i) {
        pushTok(out, s.slice(i, end + 1), "pre");
        i = end + 1;
        seenNonWs = true;
        continue;
      }
    }

    // C-family line and block comments
    if (hasCComments && ch === "/" && i + 1 < n) {
      if (s[i + 1] === "/") {
        pushTok(out, s.slice(i), "cmt");
        break;
      }
      if (s[i + 1] === "*") {
        const end = s.indexOf("*/", i + 2);
        const stop = end >= 0 ? end + 2 : n;
        pushTok(out, s.slice(i, stop), "cmt");
        i = stop;
        seenNonWs = true;
        continue;
      }
    }

    // Hash / semicolon comments
    if (hasHashComments && (ch === "#" || (lang === "config" && ch === ";"))) {
      pushTok(out, s.slice(i), "cmt");
      break;
    }

    // C/C++ preprocessor directives (#include, #define, ...)
    if (lang === "cpp" && !seenNonWs && ch === "#") {
      let j = i + 1;
      while (j < n && (s[j] === " " || s[j] === "\t")) j++;
      while (j < n && isIdentChar(s[j])) j++;
      const dir = s.slice(i, j);
      pushTok(out, dir, "pre");
      i = j;
      seenNonWs = true;
      if (/^#\s*include$/.test(dir)) {
        let ws = i;
        while (ws < n && (s[ws] === " " || s[ws] === "\t")) ws++;
        if (ws > i) {
          pushTok(out, s.slice(i, ws), "plain");
          i = ws;
        }
        if (i < n && s[i] === "<") {
          const end = s.indexOf(">", i + 1);
          if (end > i) {
            pushTok(out, s.slice(i, end + 1), "str");
            i = end + 1;
          }
        }
      }
      continue;
    }

    // Rust attributes: #[...] or #![...]
    if (lang === "rust" && ch === "#" && (s[i + 1] === "[" || (s[i + 1] === "!" && s[i + 2] === "["))) {
      let depth = 0;
      let j = i + 1;
      if (s[j] === "!") j++;
      while (j < n) {
        if (s[j] === "[") depth++;
        else if (s[j] === "]") {
          depth--;
          if (depth === 0) {
            j++;
            break;
          }
        }
        j++;
      }
      pushTok(out, s.slice(i, j), "pre");
      i = j;
      seenNonWs = true;
      continue;
    }

    // Python decorators: @decorator
    if (lang === "python" && !seenNonWs && ch === "@") {
      let j = i + 1;
      while (j < n && (isIdentChar(s[j]) || s[j] === ".")) j++;
      pushTok(out, s.slice(i, j), "pre");
      i = j;
      seenNonWs = true;
      continue;
    }

    // Shell variables: $VAR or ${VAR}
    if (lang === "shell" && ch === "$" && i + 1 < n) {
      if (s[i + 1] === "{") {
        const end = s.indexOf("}", i + 2);
        const stop = end >= 0 ? end + 1 : n;
        pushTok(out, s.slice(i, stop), "type");
        i = stop;
        seenNonWs = true;
        continue;
      }
      if (isIdentStart(s[i + 1]) || isDigit(s[i + 1])) {
        let j = i + 2;
        while (j < n && isIdentChar(s[j])) j++;
        pushTok(out, s.slice(i, j), "type");
        i = j;
        seenNonWs = true;
        continue;
      }
    }

    // Strings
    if (ch === '"' || (ch === "`" && lang === "js")) {
      const stop = scanQuoted(s, i, ch);
      const token = lang === "json" && nextNonSpace(s, stop) === ":" ? "kw" : "str";
      pushTok(out, s.slice(i, stop), token);
      i = stop;
      seenNonWs = true;
      continue;
    }
    if (ch === "'") {
      if (lang === "rust") {
        const charEnd = scanRustChar(s, i);
        if (charEnd > 0) {
          pushTok(out, s.slice(i, charEnd), "str");
          i = charEnd;
          seenNonWs = true;
          continue;
        }
        if (i + 1 < n && isIdentStart(s[i + 1])) {
          let j = i + 2;
          while (j < n && isIdentChar(s[j])) j++;
          pushTok(out, s.slice(i, j), "pre");
          i = j;
          seenNonWs = true;
          continue;
        }
      } else if (lang !== "json") {
        const stop = scanQuoted(s, i, "'");
        pushTok(out, s.slice(i, stop), "str");
        i = stop;
        seenNonWs = true;
        continue;
      }
    }

    // Numbers
    if (isDigit(ch)) {
      const stop = scanNumber(s, i);
      pushTok(out, s.slice(i, stop), "num");
      i = stop;
      seenNonWs = true;
      continue;
    }

    // Identifiers, keywords, types, Unreal macros, functions, config keys
    if (isIdentStart(ch) || (ch === "$" && lang === "js")) {
      let j = i + 1;
      while (j < n && (isIdentChar(s[j]) || (s[j] === "$" && lang === "js") || (s[j] === "-" && lang === "config" && !seenNonWs))) {
        j++;
      }
      const word = s.slice(i, j);
      let token = "plain";
      if (lang === "config" && !seenNonWs && (nextNonSpace(s, j) === "=" || nextNonSpace(s, j) === ":")) {
        token = "kw";
      } else if (preSet?.has(word)) {
        token = "pre";
      } else if (kwSet?.has(word)) {
        token = "kw";
      } else if (typeSet?.has(word)) {
        token = "type";
      } else if (lang === "rust" && s[j] === "!") {
        pushTok(out, s.slice(i, j + 1), "pre");
        i = j + 1;
        seenNonWs = true;
        continue;
      } else if (nextNonSpace(s, j) === "(") {
        token = "fn";
      } else if (
        (lang === "cpp" || lang === "rust" || lang === "js") &&
        word.length >= 2 &&
        word[0] >= "A" &&
        word[0] <= "Z" &&
        /[a-z]/.test(word)
      ) {
        token = "type";
      }
      pushTok(out, word, token);
      i = j;
      seenNonWs = true;
      continue;
    }

    // Fallback punctuation / operators
    pushTok(out, ch, "plain");
    i++;
    seenNonWs = true;
  }

  return out;
}

export function mergeSpans(syntaxSpans, diffSpans) {
  const sList = syntaxSpans ?? [];
  const dList = diffSpans ?? [];
  if (!dList.length) {
    return sList.map((s) => ({ text: s.text, token: s.token, changed: false }));
  }
  if (!sList.length) {
    return dList.map((d) => ({ text: d.text, token: "plain", changed: Boolean(d.changed) }));
  }

  const out = [];
  const emit = (text, token, changed) => {
    if (!text) return;
    const prev = out[out.length - 1];
    if (prev && prev.token === token && prev.changed === changed) prev.text += text;
    else out.push({ text, token, changed });
  };

  let si = 0, sOff = 0;
  let di = 0, dOff = 0;

  while (si < sList.length && di < dList.length) {
    const sItem = sList[si];
    const dItem = dList[di];
    const sRem = sItem.text.length - sOff;
    const dRem = dItem.text.length - dOff;
    const take = Math.min(sRem, dRem);

    if (take > 0) {
      emit(sItem.text.slice(sOff, sOff + take), sItem.token, Boolean(dItem.changed));
      sOff += take;
      dOff += take;
    }
    if (sOff >= sItem.text.length) { si++; sOff = 0; }
    if (dOff >= dItem.text.length) { di++; dOff = 0; }
  }

  while (si < sList.length) {
    const rest = sList[si].text.slice(sOff);
    if (rest) emit(rest, sList[si].token, false);
    si++;
    sOff = 0;
  }

  return out;
}

function countNonWs(str) {
  let n = 0;
  for (let i = 0; i < str.length; i++) {
    const ch = str.charCodeAt(i);
    if (ch !== 32 && ch !== 9) n++;
  }
  return n;
}

function wordDiffSimilarity(oldText, newText, oldSpans, oldNonWs, newNonWs) {
  const oCount = oldNonWs ?? countNonWs(oldText);
  const nCount = newNonWs ?? countNonWs(newText);
  const denom = Math.max(oCount, nCount);
  if (denom === 0) return 0;

  let unchangedNonWs = 0;
  for (const sp of oldSpans) {
    if (sp.changed) continue;
    unchangedNonWs += countNonWs(sp.text);
  }
  return unchangedNonWs / denom;
}

function plainSegments(text, lang) {
  return tokenizeCode(text, lang).map((s) => ({ text: s.text, token: s.token, changed: false }));
}

export function buildUnifiedRows(lines, filePath = "") {
  const lang = detectLanguage(filePath);
  const rows = [];
  const hunkIndices = [];
  let old = 0;
  let next = 0;
  let added = 0;
  let deleted = 0;

  for (const raw of lines ?? []) {
    const line = cleanLine(raw);
    if (line.startsWith("@@")) {
      const hunk = parseHunkHeader(line);
      if (hunk) {
        old = hunk.oldStart;
        next = hunk.newStart;
        hunkIndices.push(rows.length);
        rows.push({ kind: "@", text: line, hunk, hunkIndex: hunkIndices.length, hunkTotal: 0 });
        continue;
      }
    }
    const ch = line[0];
    if (ch === "-") {
      deleted++;
      rows.push({ kind: "-", old: old++, text: line.slice(1), segments: null });
    } else if (ch === "+") {
      added++;
      rows.push({ kind: "+", next: next++, text: line.slice(1), segments: null });
    } else if (ch === " ") {
      rows.push({ kind: " ", old: old++, next: next++, text: line.slice(1), segments: null });
    } else {
      rows.push({ kind: "", text: line, segments: null });
    }
  }

  const hunkCount = hunkIndices.length;
  for (const idx of hunkIndices) {
    rows[idx].hunkTotal = hunkCount;
  }

  // Pair consecutive '-' and '+' runs inside each hunk for intra-line word diffing.
  let i = 0;
  while (i < rows.length) {
    const r = rows[i];
    if (r.kind === "@") {
      i++;
      continue;
    }
    if (r.kind === "-") {
      const dStart = i;
      while (i < rows.length && rows[i].kind === "-") i++;
      const dEnd = i;
      const aStart = i;
      while (i < rows.length && rows[i].kind === "+") i++;
      const aEnd = i;

      const dLen = dEnd - dStart;
      const aLen = aEnd - aStart;
      const pairCount = dLen + aLen <= PAIR_MAX_RUN ? Math.min(dLen, aLen) : 0;

      for (let k = 0; k < pairCount; k++) {
        const dRow = rows[dStart + k];
        const aRow = rows[aStart + k];
        const dNonWs = countNonWs(dRow.text);
        const aNonWs = countNonWs(aRow.text);
        const maxNonWs = Math.max(dNonWs, aNonWs);
        const minNonWs = Math.min(dNonWs, aNonWs);
        if (maxNonWs === 0 || minNonWs / maxNonWs < PAIR_MIN_SIMILARITY) {
          dRow.segments = plainSegments(dRow.text, lang);
          aRow.segments = plainSegments(aRow.text, lang);
          continue;
        }
        const wd = computeWordDiff(dRow.text, aRow.text);
        const sim = wordDiffSimilarity(dRow.text, aRow.text, wd.oldSpans, dNonWs, aNonWs);
        if (sim >= PAIR_MIN_SIMILARITY) {
          dRow.segments = mergeSpans(tokenizeCode(dRow.text, lang), wd.oldSpans);
          aRow.segments = mergeSpans(tokenizeCode(aRow.text, lang), wd.newSpans);
        } else {
          dRow.segments = plainSegments(dRow.text, lang);
          aRow.segments = plainSegments(aRow.text, lang);
        }
      }
      for (let k = pairCount; k < dLen; k++) {
        const row = rows[dStart + k];
        row.segments = plainSegments(row.text, lang);
      }
      for (let k = pairCount; k < aLen; k++) {
        const row = rows[aStart + k];
        row.segments = plainSegments(row.text, lang);
      }
      continue;
    }

    r.segments = plainSegments(r.text, lang);
    i++;
  }

  return { rows, hunkIndices, hunkCount, added, deleted };
}

export function buildSplitRowsFromUnified(unified) {
  const src = unified?.rows ?? [];
  const rows = [];
  const hunkIndices = [];

  let i = 0;
  while (i < src.length) {
    const r = src[i];
    if (r.kind === "@") {
      hunkIndices.push(rows.length);
      rows.push({
        kind: "@",
        hunk: r.hunk,
        hunkIndex: r.hunkIndex,
        hunkTotal: r.hunkTotal,
        text: r.text,
      });
      i++;
      continue;
    }
    if (r.kind === " ") {
      rows.push({
        kind: "pair",
        left: { kind: " ", lineNo: r.old, text: r.text, segments: r.segments },
        right: { kind: " ", lineNo: r.next, text: r.text, segments: r.segments },
      });
      i++;
      continue;
    }
    if (r.kind === "-") {
      const delRun = [];
      while (i < src.length && src[i].kind === "-") delRun.push(src[i++]);
      const addRun = [];
      while (i < src.length && src[i].kind === "+") addRun.push(src[i++]);
      const n = Math.max(delRun.length, addRun.length);
      for (let k = 0; k < n; k++) {
        const d = delRun[k];
        const a = addRun[k];
        rows.push({
          kind: "pair",
          left: d ? { kind: "-", lineNo: d.old, text: d.text, segments: d.segments } : null,
          right: a ? { kind: "+", lineNo: a.next, text: a.text, segments: a.segments } : null,
        });
      }
      continue;
    }
    if (r.kind === "+") {
      rows.push({
        kind: "pair",
        left: null,
        right: { kind: "+", lineNo: r.next, text: r.text, segments: r.segments },
      });
      i++;
      continue;
    }
    rows.push({
      kind: "pair",
      left: { kind: r.kind, lineNo: undefined, text: r.text, segments: r.segments },
      right: { kind: r.kind, lineNo: undefined, text: r.text, segments: r.segments },
    });
    i++;
  }

  return {
    rows,
    hunkIndices,
    hunkCount: hunkIndices.length,
    added: unified?.added ?? 0,
    deleted: unified?.deleted ?? 0,
  };
}

export function buildSplitRows(lines, filePath = "") {
  return buildSplitRowsFromUnified(buildUnifiedRows(lines, filePath));
}

export function diffWidth(rows, gutter = 120) {
  let max = 300;
  for (const r of rows ?? []) {
    const w = (r.text?.length ?? 0) * 7.2 + gutter;
    if (w > max) max = w;
  }
  return Math.ceil(max);
}

export function splitDiffWidth(rows, gutter = 72) {
  let maxHalf = 260;
  let maxFull = 520;
  for (const r of rows ?? []) {
    if (r.kind === "@") {
      const w = (r.text?.length ?? 0) * 7.2 + 120;
      if (w > maxFull) maxFull = w;
      continue;
    }
    const lw = (r.left?.text?.length ?? 0) * 7.2 + gutter;
    const rw = (r.right?.text?.length ?? 0) * 7.2 + gutter;
    if (lw > maxHalf) maxHalf = lw;
    if (rw > maxHalf) maxHalf = rw;
  }
  return Math.ceil(Math.max(maxFull, maxHalf * 2 + 16));
}

const DARK_SYNTAX = {
  synKw: "#d6b4ff",
  synType: "#8cc8ff",
  synStr: "#ead09a",
  synNum: "#f5c284",
  synCmt: "#b6c2cf",
  synFn: "#8cd8ff",
  synPre: "#f2a6da",
};

const LIGHT_SYNTAX = {
  synKw: "#6232b5",
  synType: "#054794",
  synStr: "#733c04",
  synNum: "#8f3700",
  synCmt: "#3d454e",
  synFn: "#05537a",
  synPre: "#82274c",
};

// Perceptually balanced diff palettes for dark/light and default/CVD-safe (blue/amber) modes.
// Every syntax token and default foreground meets WCAG AA (>= 4.5:1) over both row and word-diff washes.
export function palette(dark, mode = "default") {
  const cvd = mode === "cvd";
  if (dark) {
    return cvd
      ? {
          addBg: "#122234",
          delBg: "#2e1e12",
          addWordBg: "#1b4269",
          delWordBg: "#593515",
          add: "#58a6ff",
          del: "#f0a04b",
          addGutterBg: "#172d45",
          delGutterBg: "#3b2716",
          hunkBg: "#1d1d2e",
          hunkFg: "#c4b5ff",
          hunkBorder: "#32324f",
          emptyBg: "#161920",
          ...DARK_SYNTAX,
        }
      : {
          addBg: "#13261d",
          delBg: "#2e171b",
          addWordBg: "#1d4a34",
          delWordBg: "#5a222b",
          add: "#56d364",
          del: "#ff7b72",
          addGutterBg: "#173226",
          delGutterBg: "#3a1d22",
          hunkBg: "#162233",
          hunkFg: "#8cc8ff",
          hunkBorder: "#253b59",
          emptyBg: "#161920",
          ...DARK_SYNTAX,
        };
  }
  return cvd
    ? {
        addBg: "#edf5ff",
        delBg: "#fff5e8",
        addWordBg: "#c4dfff",
        delWordBg: "#ffddb5",
        add: "#0550ae",
        del: "#9a3b00",
        addGutterBg: "#dcecff",
        delGutterBg: "#ffead1",
        hunkBg: "#f2effc",
        hunkFg: "#5c31ab",
        hunkBorder: "#d8ccfa",
        emptyBg: "#f6f8fa",
        ...LIGHT_SYNTAX,
      }
    : {
        addBg: "#eafbef",
        delBg: "#fff0ef",
        addWordBg: "#b8f2c6",
        delWordBg: "#ffd0ce",
        add: "#177533",
        del: "#b51c27",
        addGutterBg: "#dafbe1",
        delGutterBg: "#ffe0df",
        hunkBg: "#eef5ff",
        hunkFg: "#0550ae",
        hunkBorder: "#c8dfff",
        emptyBg: "#f6f8fa",
        ...LIGHT_SYNTAX,
      };
}

export function statRatio(added, deleted, slots = 5) {
  const a = Math.max(0, Number(added) || 0);
  const d = Math.max(0, Number(deleted) || 0);
  const n = Math.max(0, Math.floor(Number(slots) || 0));
  const total = a + d;
  if (total === 0 || n === 0) {
    return { addBlocks: 0, delBlocks: 0, neutralBlocks: n };
  }
  if (total <= n) {
    return { addBlocks: a, delBlocks: d, neutralBlocks: n - total };
  }
  if (a === 0) return { addBlocks: 0, delBlocks: n, neutralBlocks: 0 };
  if (d === 0) return { addBlocks: n, delBlocks: 0, neutralBlocks: 0 };
  if (n === 1) {
    return a >= d
      ? { addBlocks: 1, delBlocks: 0, neutralBlocks: 0 }
      : { addBlocks: 0, delBlocks: 1, neutralBlocks: 0 };
  }
  let addBlocks = Math.round((a / total) * n);
  addBlocks = Math.max(1, Math.min(n - 1, addBlocks));
  return { addBlocks, delBlocks: n - addBlocks, neutralBlocks: 0 };
}

/**
 * A small syntax highlighter for diff lines.
 *
 * Deliberately modest: one pass over a single line, no state carried between
 * lines, a short keyword list per language. A diff row is one line of one
 * version of a file, so a multi-line comment or string cannot be tracked and
 * the first line of one is coloured while its continuation is not. That is the
 * cost of not shipping a full highlighter, and it is a cosmetic one.
 *
 * Safe by construction: the output is a list of `{text, cls}` runs that React
 * renders as text inside spans. No HTML string is ever built, so a line that
 * contains markup is just characters.
 *
 * Linear time: every loop advances the cursor, so a hostile line (a million
 * quote characters, say) costs a million steps, not a million squared.
 */

export type TokenClass = "kw" | "str" | "com" | "num" | "ty" | "pun" | "";

export interface Token {
  readonly text: string;
  readonly cls: TokenClass;
}

interface Lang {
  readonly keywords: ReadonlySet<string>;
  /** Strings an identifier-start cannot begin a comment with, e.g. "//" or "#". */
  readonly lineComments: readonly string[];
  readonly quotes: string;
  /** Capitalised identifiers are types (Rust, TypeScript, Python classes...). */
  readonly capitalisedTypes: boolean;
}

const set = (words: string) => new Set(words.split(/\s+/).filter(Boolean));

const RUST = set(
  "as async await break const continue crate dyn else enum extern false fn for if impl in let loop match mod move mut pub ref return self Self static struct super trait true type unsafe use where while",
);
const TS = set(
  "abstract any as async await boolean break case catch class const continue declare default delete do else enum export extends false finally for from function if implements import in instanceof interface let new null number of private protected public readonly return static string super switch this throw true try type typeof undefined var void while yield",
);
const PY = set(
  "and as assert async await break class continue def del elif else except False finally for from global if import in is lambda None nonlocal not or pass raise return True try while with yield self",
);
const GO = set(
  "break case chan const continue default defer else fallthrough false for func go goto if import interface map nil package range return select struct switch true type var",
);
const SH = set("case do done elif else esac fi for function if in then until while export local return echo cd exit set unset source");
const JAVA = set(
  "abstract boolean break byte case catch char class const continue default do double else enum extends false final finally float for if implements import instanceof int interface long new null package private protected public return short static super switch this throw throws true try void volatile while var",
);
const C = set(
  "auto break case char const continue default do double else enum extern float for goto if inline int long register return short signed sizeof static struct switch typedef union unsigned void volatile while bool true false nullptr class namespace template typename using new delete public private protected virtual",
);
const SQL = set(
  "select from where insert into values update set delete create table drop alter index join left right inner outer on group by order having limit and or not null is as distinct union primary key foreign references",
);

const LANGS: Record<string, Lang> = {
  rust: { keywords: RUST, lineComments: ["//"], quotes: '"', capitalisedTypes: true },
  ts: { keywords: TS, lineComments: ["//"], quotes: "\"'`", capitalisedTypes: true },
  python: { keywords: PY, lineComments: ["#"], quotes: "\"'", capitalisedTypes: true },
  go: { keywords: GO, lineComments: ["//"], quotes: "\"`'", capitalisedTypes: true },
  shell: { keywords: SH, lineComments: ["#"], quotes: "\"'", capitalisedTypes: false },
  java: { keywords: JAVA, lineComments: ["//"], quotes: "\"'", capitalisedTypes: true },
  c: { keywords: C, lineComments: ["//"], quotes: "\"'", capitalisedTypes: false },
  json: { keywords: set("true false null"), lineComments: [], quotes: '"', capitalisedTypes: false },
  yaml: { keywords: set("true false null yes no"), lineComments: ["#"], quotes: "\"'", capitalisedTypes: false },
  toml: { keywords: set("true false"), lineComments: ["#"], quotes: "\"'", capitalisedTypes: false },
  css: { keywords: set("important"), lineComments: [], quotes: "\"'", capitalisedTypes: false },
  sql: { keywords: SQL, lineComments: ["--"], quotes: "'\"", capitalisedTypes: false },
  markdown: { keywords: new Set(), lineComments: [], quotes: "", capitalisedTypes: false },
};

const BY_EXTENSION: Record<string, keyof typeof LANGS> = {
  rs: "rust", ts: "ts", tsx: "ts", js: "ts", jsx: "ts", mjs: "ts", cjs: "ts", py: "python", go: "go",
  sh: "shell", bash: "shell", zsh: "shell", java: "java", kt: "java", c: "c", h: "c", cc: "c", cpp: "c", hpp: "c",
  json: "json", yaml: "yaml", yml: "yaml", toml: "toml", css: "css", scss: "css", sql: "sql", md: "markdown",
};

const BY_NAME: Record<string, keyof typeof LANGS> = { Makefile: "shell", Dockerfile: "shell", Cargo: "toml" };

/** The highlighter's language for a file path, or `null` for plain text. */
export function languageFor(path: string): string | null {
  const name = path.slice(path.lastIndexOf("/") + 1);
  if (name in BY_NAME) return BY_NAME[name] ?? null;
  const dot = name.lastIndexOf(".");
  if (dot <= 0) return null;
  return BY_EXTENSION[name.slice(dot + 1).toLowerCase()] ?? null;
}

const isIdentStart = (c: string) => /[A-Za-z_]/.test(c);
const isIdentPart = (c: string) => /[A-Za-z0-9_]/.test(c);
const isDigit = (c: string) => c >= "0" && c <= "9";

/** Lines longer than this are not tokenised: a minified blob is not worth colouring. */
export const MAX_HIGHLIGHT_LINE = 2000;

export function highlightLine(line: string, language: string | null): Token[] {
  const lang = language ? LANGS[language] : undefined;
  if (!lang || line.length === 0 || line.length > MAX_HIGHLIGHT_LINE) return [{ text: line, cls: "" }];

  const out: Token[] = [];
  let plain = "";
  const flush = () => {
    if (plain) out.push({ text: plain, cls: "" });
    plain = "";
  };
  const push = (text: string, cls: TokenClass) => {
    flush();
    out.push({ text, cls });
  };

  let i = 0;
  while (i < line.length) {
    const c = line[i]!;

    const comment = lang.lineComments.find((m) => line.startsWith(m, i));
    if (comment !== undefined) {
      push(line.slice(i), "com");
      break;
    }

    if (lang.quotes.includes(c)) {
      let j = i + 1;
      while (j < line.length && line[j] !== c) j += line[j] === "\\" ? 2 : 1;
      const end = Math.min(j + 1, line.length);
      push(line.slice(i, end), "str");
      i = end;
      continue;
    }

    if (isDigit(c)) {
      let j = i + 1;
      while (j < line.length && /[0-9A-Za-z_.]/.test(line[j]!)) j++;
      push(line.slice(i, j), "num");
      i = j;
      continue;
    }

    if (isIdentStart(c)) {
      let j = i + 1;
      while (j < line.length && isIdentPart(line[j]!)) j++;
      const word = line.slice(i, j);
      if (lang.keywords.has(word)) push(word, "kw");
      else if (lang.capitalisedTypes && c >= "A" && c <= "Z") push(word, "ty");
      else plain += word;
      i = j;
      continue;
    }

    plain += c;
    i++;
  }
  flush();
  return out;
}

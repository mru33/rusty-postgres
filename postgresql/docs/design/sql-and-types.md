# SQL and types

This chapter documents the SQL front end and the value layer:
`rusty_sql` (lexer, parser, AST, diagnostics, deparser, JSONPath),
`rusty_types` (the `Datum` type system, type I/O, numeric, datetime and time
zones, JSON/JSONB, arrays, ranges, text search, network, money, UUID, XML) and
`rusty_encoding` (encodings, collations, `LIKE`, case conversion,
normalization and fuzzy text).

All three crates are `std`-only and `#![forbid(unsafe_code)]`
(`rusty_sql/src/lib.rs`, `rusty_types/src/lib.rs`, `rusty_encoding/src/lib.rs`).

## 1. Lexer

`lex(input) -> Result<Vec<Token>, LexError>` appends a final `TokenKind::Eof`
(`rusty_sql/src/lexer.rs:Lexer::tokenize`).

`TokenKind`: `Ident`, `QuotedIdent`, `Keyword`, `String`, `UnicodeString`,
`BitString`, `HexString`, `Number`, `Parameter(u32)`, `Operator(String)`,
`Punct(Punct)`, `Eof`.

`Punct` is only `(`, `)`, `[`, `]`, `,`, `;`, `.`, `:`, `::`. Every other
symbolic run is an `Operator`. Each token carries a byte `Span`.

Rules:

- Unquoted identifiers are ASCII-lowercased. They start with a letter, `_`, or
  any non-ASCII character, and continue with those plus digits and `$`
  (`lex_ident`, `is_ident_start`, `is_ident_cont`).
- Quoted identifiers `"..."` preserve case; `""` is an embedded quote; an
  empty identifier is an error.
- Strings: `'...'` with doubled quotes. `E'...'` enables backslash escapes
  (`\b \f \n \r \t`, 1-3 octal digits with `>0xff` rejected, `\x` up to 2 hex,
  `\u` 4 hex, `\U` 8 hex). Standard strings do not process backslashes
  (`lex_escape`, `read_hex_digits`).
- `U&'...'` stays raw in `UnicodeString` so the parser can apply `UESCAPE`
  (decoding in `parser.rs:decode_unicode_escapes`).
- `B'...'`/`X'...'` are validated as binary/hex digits.
- Dollar quoting `$tag$...$tag$` yields `String`; `$1` yields `Parameter`;
  invalid tags or unterminated input are errors (`lex_dollar`).
- Numbers: decimal with optional fraction and exponent, plus `0x`/`0o`/`0b`
  prefixes and `_` separators between digits; trailing junk is rejected
  (`lex_number`, `check_numeric_junk`).
- Comments: `--` to end of line and nested `/* ... */`.
- Operators are maximal runs of `+ - * / < > = ~ ! @ # % ^ & | \` ?`, stopping
  before `--` or `/*`.
- Keywords come from one `define_keywords!` list that generates the enum, the
  spelling table and reverse lookup; lookup is ASCII-case-insensitive. Only
  structurally needed words are keywords; type names stay identifiers.

`LexError { message, position }` reports a byte offset. The lexer never
panics.

## 2. Parser

A hand-written recursive-descent parser over the token vector.
`parse_sql` lexes and calls `Parser::parse_statements`, which accepts
`;`-separated statements and turns stray semicolons into `Statement::Empty`
(`rusty_sql/src/parser.rs`).

`parse_statement` dispatches: `SELECT` (and parenthesized queries), `INSERT`,
`UPDATE`, `DELETE`, `MERGE`, `CREATE`, `DROP`, `ALTER`, `TRUNCATE`,
transaction commands, `SET`, `SHOW`, `EXPLAIN`, `COPY`, `PREPARE`, `EXECUTE`,
`DEALLOCATE`, `VACUUM`, `ANALYZE`, `COMMENT`, `WITH`-prefixed statements, and
the word-led `SECURITY LABEL` and `IMPORT FOREIGN SCHEMA`.

`CREATE` covers table, index, sequence, view, schema, type (enum only),
function, role, domain, trigger, publication, subscription, aggregate, text
search, statistics, cast, operator/class/family, policy and foreign table.
Anything else is a syntax error.

### 2.1 Expression precedence

```
or
 and
 not
 is
 comparison
 like level
 other operator
 additive
 multiplicative
 exponent
 unary
 postfix        ::type, [i], [lo:hi], .field
 primary
```

`^` is left-associative and binds less tightly than unary minus, so `-2^2`
parses as `(-2)^2` (`parse_exponent`, module doc).

Set-operation precedence: `UNION`/`EXCEPT` = 1, `INTERSECT` = 2, by precedence
climbing in `parse_select_body`.

The query tail supports `ORDER BY` (with `USING op`, `ASC/DESC`,
`NULLS FIRST/LAST`), repeated `LIMIT`/`OFFSET`/`FETCH`, and
`FOR UPDATE/SHARE/NO KEY UPDATE/KEY SHARE` with `OF`, `NOWAIT` and
`SKIP LOCKED`.

### 2.2 FROM

A comma list of items, each chained with `[NATURAL] [INNER|LEFT|RIGHT|FULL|
CROSS] JOIN` and `ON`/`USING`. A `(` in `FROM` is always parsed as a subquery,
so parenthesized join trees are not expressible (`parse_from_item`,
`parse_from_relation`).

### 2.3 Error recovery

`parse_sql_recover` turns failed statements into `Statement::Error(span)` and
failed select targets into `ExprKind::Error`, synchronizes at `;`, `)`, or a
`FROM/WHERE/GROUP/ORDER/JOIN` keyword, with a budget of `ERROR_BUDGET = 20`,
then reports a final `54001` “too many errors” diagnostic
(`parse_sql_recover`, `recover_statement`, `synchronize_select_item`,
`record_error`).

`ParseError { message, position, near }` displays as
`... at or near "<near>"` or `... at end of input`.

## 3. AST

`rusty_sql/src/ast.rs` is a purely syntactic tree: type names stay
`TypeName { words, modifiers, array_dims, span }`, literals keep their source
spelling, and nothing is resolved against the catalog.

`Statement` has roughly 48 variants covering queries and DML, DDL
(`CreateTable`, `CreateIndex`, `Drop`, `AlterTable`, `Truncate`,
`CreateSequence`, `CreateView`, `CreateSchema`, `CreateRole`, `CreateDomain`,
`CreateType`, `CreateFunction`, `CreateTrigger`, ...), utility statements
(`Transaction`, `Set`, `Show`, `Explain`, `Copy`, `Prepare`, `Execute`,
`Deallocate`, `Vacuum`, `Analyze`) and the recovery nodes `Error(Span)` and
`Empty(Span)`.

Query tree: `SelectStmt { with, body, order_by, limit, offset, fetch,
locking }`, with `SelectBody::{Simple, SetOp, Nested}` and `SimpleSelect
{ distinct, targets, from, selection, group_by, having, window }`.

DML trees: `InsertStmt` (`InsertSource::{Values, Select, DefaultValues}`,
`OnConflict`, `ConflictTarget`, `ConflictAction`), `UpdateStmt`, `DeleteStmt`,
`MergeStmt`.

Expressions: `Expr { kind, span }` with `ExprKind` covering `ColumnRef`,
`Literal`, `Parameter`, `Unary`, `Binary`, `IsNull`, `IsBool`,
`IsDistinctFrom`, `Between`, `InList`, `InSubquery`, `Like`, `Case`, `Cast`,
`Subscript`, `FieldAccess`, `Function`, `Coalesce`, `NullIf`, `Greatest`,
`Least`, `Array`, `ArraySubquery`, `Row`, `Subquery`, `Exists`, `AnyAll`,
`Nested`, `Interval`, `TypedLiteral`, `JsonFunction`, `JsonTable`, `Default`
and `Error`.

`BinaryOp` includes `Or`, `And`, comparisons, arithmetic, `Exp`, the `LIKE`
family and `Other(String)` for arbitrary operators.

Every node carries a `Span`; identifiers are `Ident { value, quoted, span }`
and names are `ObjectName { parts, span }`.

## 4. Diagnostics

`Span { start, end }` is a half-open byte range with `merge`, `len`,
`is_empty` and `text(source)` (`rusty_sql/src/span.rs`).

`Diagnostic { code, level, message, spans, children, suggestions }` with
levels `Error`/`Warning`/`Notice`. `SpanLabel` optionally stores the line
number, line start and line text, filled by `with_source`.

`Diagnostic::render` prints PostgreSQL style:

```
ERROR: message
LINE n: <line text>
        ^^^^ label
DETAIL: child
HINT: suggestion
```

Without line information it prints `at byte N`. A `ParseError` maps to
SQLSTATE `42601`, and “too many errors” to `54001`. `to_plain_text` emits a
JSON-ish diagnostic document.

## 5. Deparser

`deparse_statement`/`deparse_statements` render the AST back to SQL, driven by
`DeparseOptions` (`indent_width` 4, `keyword_case`, `quote_identifiers`,
`max_line_width` 80, `newline_before_select_list`)
(`rusty_sql/src/deparse.rs`).

- It covers every `Statement` variant; `Error` emits nothing and `Empty`
  emits `;`.
- A select is rendered compactly first and only re-rendered multi-line when
  the compact text exceeds `max_line_width`.
- Identifier quoting under `Auto`: quote when the identifier was quoted, is a
  keyword, is empty, starts with a digit, or contains anything outside
  `[a-z0-9_]` (`needs_quotes`, `needs_quotes_chars`).
- Strings render with doubled quotes, `E'...'` when a backslash is present,
  and `$q$...$q$` (counter-suffixed if needed) for long strings containing
  quotes or backslashes.

Round-trip testing (`roundtrip_ok`) deparses, reparses and compares the `Debug`
renderings after stripping every span field. Spans and comments are not
preserved. Some source spellings are normalized: `!=` becomes `<>`, `~~`
becomes `LIKE`, and `SIMILAR TO` is stored as `Like` so it deparses as `LIKE`.

## 6. The type system

### 6.1 Datum

`Datum` (`rusty_types/src/datum.rs`) variants: `Null`, `Bool`, `Int2`, `Int4`,
`Int8`, `Oid`, `Float4`, `Float8`, `Numeric`, `Text`, `Bytea`, `Date`, `Time`,
`Timestamp`, `TimestampTz`, `Interval`, `Json(String)`, `Jsonb(String)`,
`JsonPath`, `Array`, `Range`, `Multirange`, `Uuid`, `Inet`, `Cidr`, `MacAddr`,
`TsVector`, `TsQuery`, `Money`, `Xml`, `Tid`, `Xid`, `Xid8`, `Cid`,
`OidVector`, `Int2Vector`, `PgLsn`, `RegClass`, `RegType`, `RegProc`,
`RegNamespace`, `RegRole`.

`type_oid` maps each variant to its OID; `Null` and `Array` return
`OID_INVALID` because array OIDs are not modelled. `type_name` returns
internal names such as `int4`, `timestamptz` and `jsonb`. `Display` implements
PostgreSQL text output: booleans as `t`/`f`, `bytea` as `\x` hex, floats as
`NaN`/`Infinity`/`-Infinity`, arrays via `array::format`.

`rusty_types/src/oid.rs` defines PostgreSQL `pg_type` OIDs
(`OID_BOOL=16`, `OID_INT4=23`, `OID_TEXT=25`, `OID_FLOAT8=701`,
`OID_NUMERIC=1700`, `OID_TIMESTAMPTZ=1184`, `OID_JSONB=3802`, ...).

### 6.2 Type I/O

`TypeIo` (`rusty_types/src/typeio.rs`) converts text and binary wire formats.

`from_text(oid, text)` is implemented for bool, int2/4/8, oid, tid, xid, xid8,
cid, oidvector, int2vector, pg_lsn, the `reg*` types, float4/8, numeric, the
text family, bytea, date, time, timestamp, timestamptz, interval, uuid, inet,
cidr, macaddr, json, jsonb, the int4/int8/num/date/ts ranges and
int4multirange. Unknown OIDs return `42704`.

Binary encoding is PostgreSQL's big-endian wire layout: fixed integers, float
bit patterns, UTF-8 text, numeric base-10000, date as i32 days, time and
timestamp(tz) as i64 micros, interval as `(micros, days, months)`, UUID as 16
bytes, jsonb as a version byte plus nodes, `inet/cidr` as
family/prefix/is_cidr/length/address, and ranges with flags. Trailing bytes are
rejected. Constants: `MAX_ARRAY_DIMENSIONS = 6`, `JSONB_VERSION = 1`, JSONB
kinds `JB_ARRAY=0x0 .. JB_NULL=0x5`, range flags `RANGE_EMPTY=0x01`,
`RANGE_LB_INC=0x02`, `RANGE_UB_INC=0x04`, `RANGE_LB_INF=0x08`,
`RANGE_UB_INF=0x10`.

Typmods follow PostgreSQL:

```
numeric(p,s)  = ((p << 16) | s) + 4
varchar(n)    = n + 4
bpchar(n)     = n + 4
timestamp(p)  = p
interval      = field mask in the high bits plus precision
NUMERIC_MAX_PRECISION = 1000
MAX_TEXT_TYPMOD       = 10_485_760
```

### 6.3 Numeric

`Numeric` follows PostgreSQL's on-disk model (`rusty_types/src/numeric.rs`):

```
Numeric { sign, digits: Vec<u16>, weight: i16, dscale: u16 }
value = Σ digits[i] * 10000^(weight - i)
BASE = 10_000, four decimal digits per limb
```

`NumericSign` is `Positive`, `Negative`, `NaN`, `PositiveInfinity` or
`NegativeInfinity`. Ordering is `-Infinity < finite < Infinity < NaN`, and
`NaN == NaN`. `MAX_DSCALE = 16_383`.

The `i128` API (`Numeric::new(coefficient, scale)`, `Numeric::coefficient`) is
a compatibility fast path; `to_i128` returns `None` rather than losing
information. Note that `rusty_types/src/lib.rs` still describes `Numeric` as
“backed by an i128 coefficient and an i16 scale”, while `numeric.rs` stores
base-10000 limbs.

Parsing accepts `[+-]digits[.digits][e[+-]digits]`, `NaN`, `Infinity` and
`-Infinity` (case-insensitive). Arithmetic: `checked_add`, `checked_sub`,
`checked_mul` (schoolbook), `checked_div` (long division), `checked_rem`,
`power(i32)` (binary exponentiation) and `sqrt` (Newton iteration, at most 100
rounds). Division scale is
`max(16 - qweight*4, dscale(left), dscale(right))`, clamped to `MAX_DSCALE`.
Rounding is half away from zero; `trunc`, `floor`, `ceil`, `abs` and
`checked_neg` also exist.

## 7. Datetime and time zones

`rusty_types/src/datetime.rs` uses PostgreSQL's epoch 2000-01-01:

```
Date(i32)            days since 2000-01-01
Time(i64)            microseconds since midnight
Timestamp(i64)       microseconds since the epoch
TimestampTz(i64)     same instant, UTC
Interval { months: i32, days: i32, micros: i64 }
```

Civil conversion uses Howard Hinnant's `days_from_civil`/`civil_from_days`,
exact for the proleptic Gregorian calendar; parsing accepts years 1-9999.
`UNIX_TO_POSTGRES_DAYS = 10_957`. There is no infinity representation for
date or timestamp.

`TimestampTz` is timezone-free: it stores the same UTC instant as
`Timestamp`, prints `+00`, and parsing strips `+00`, `+0000`, `-00` or `Z`
without applying any offset conversion. Zone conversion is a separate API.

`rusty_types/src/timezone.rs`:

- `TzifZone::parse` handles TZif v1/v2/v3 (transitions, local time types,
  abbreviations, DST flags, POSIX footer; leap seconds skipped).
- `TimeZoneDatabase` resolves names case-sensitively from
  `DEFAULT_ZONEINFO_ROOT = "/usr/share/zoneinfo"` with a bounded cache of 64
  entries; fixed offsets such as `+05:30`, `-08` and `UTC+2` are accepted.
- Exactly five zones are embedded in the binary: `UTC`, `America/New_York`,
  `Europe/Berlin`, `Asia/Kolkata`, `Australia/Lord_Howe`
  (`rusty_types/src/embedded_tz.rs:EMBEDDED_ZONES`).
- `local_to_utc` probes offsets ±2 days and reports `Ambiguous` (repeated
  hour) or `Gap` (skipped hour); `local_to_utc_resolved` picks the earlier
  instant for folds and the pre-transition offset for gaps.
- POSIX TZ footer rules (`M m.w.d`) are evaluated after the last transition.
- Interval parsing accepts `<number> <unit>` pairs (year/month/week/day/hour/
  minute/second/millisecond/microsecond, singular or plural) and
  `HH:MM[:SS[.ffffff]]`; months and days stay separate because their lengths
  vary.

## 8. JSON and JSONPath

- **Text `json`** (`rusty_types/src/json.rs`): `JsonValue::{Null, Bool,
  Number(String), String, Array, Object(Vec<(String, JsonValue)>)}` preserves
  key order and duplicate keys; numbers keep their source text; nesting is
  capped at `MAX_DEPTH = 256`; errors carry a byte offset.
- **`jsonb`** (`jsonb.rs`): `Jsonb(JsonValue)` canonicalizes recursively --
  object keys sorted (length first, then bytes), duplicates removed with the
  last value winning, numbers normalized by `Decimal`. Ordering rank is
  `Object > Array > String > Number > Boolean > Null`.
- Implemented jsonb operators/functions (as methods): `->`, `#>`, `->>`,
  `#>>`, `?`, `?|`, `?&`, `@>`, `<@`, `||`, `-`, `#-`, `jsonb_typeof`,
  `jsonb_array_length`, `jsonb_object_keys`, `jsonb_each`,
  `jsonb_array_elements`, `jsonb_strip_nulls`.
- `to_jsonb(Datum)` follows PostgreSQL conversion rules; non-finite floats
  become the strings `"NaN"`, `"Infinity"`, `"-Infinity"`.
- `parse_path` parses `{a,b,0}` array-literal paths with quotes and backslash
  escapes.
- **SQL `jsonpath`** (`jsonpath.rs`): `JsonPath { mode, steps }` with steps
  `Member`, `MemberWildcard`, `ArrayIndex`, `ArrayIndexes`, `ArrayWildcard`,
  `Recursive`, `Filter(JsonPathExpr)`, `Method(Type|Size|Double|KeyValue)`.
  Filter expressions are `Exists`, `Comparison`, `And`, `Or`, `Not`,
  `StartsWith`, `LikeRegex`, `Literal`; evaluation is lax (skip/unwrap
  mismatches) or strict (structural errors).
- `like_regex` uses a minimal matcher (literals, `.`, `^`, `$`, classes,
  `\d \w \s`, `* + ?`); groups and alternation return `Unsupported`.
- `rusty_sql/src/jsonpath.rs` is a separate parse-only front end with its own
  `JsonPathExpr` and precedence (`||`=1, `&&`=2, comparisons=3, `+ -`=4,
  `* / %`=5).

## 9. Arrays, ranges and text search

- **Arrays** (`array.rs`): `ParsedArray { dimensions, elements }` keeps
  `[l:u]` bounds and flat `Option<String>` elements. Text syntax is `{...}`
  with nested braces, quoted elements (`\"`, `\\`) and unquoted `NULL`;
  `MAX_DEPTH = 256`; `to_datum_with` builds nested `Datum::Array`. `format`
  renders `{...}` with quoting.
- **Ranges** (`range.rs`): `Range<T> { lower: Bound<T>, upper: Bound<T> }`
  with `Bound::{Unbounded, Included, Excluded}`. Emptiness is structural:
  `[1,1)`, `(1,1]` and `(1,1)` are empty while `[1,1]` is a singleton; integer
  ranges are not discretely canonicalized. Operations: `contains`,
  `contains_range`, `overlaps`, `strictly_left_of`, `strictly_right_of`,
  `adjacent_to`, `canonical`, `union`, `intersection`, `difference`.
  `Multirange<T>` is normalized (sorted, disjoint, adjacent ranges merged)
  with `add`, `union`, `intersection`, `difference`. `RangeDatum` covers
  int4range, int8range, numrange, daterange and tsrange, with the matching
  multiranges.
- **Text search**: `TsVector` is a sorted, deduplicated set of
  `TsLexeme { word, positions: Vec<(u16, Weight)> }`, weights `A`-`D`,
  `MAX_POSITIONS = 256`, `MAX_POSITION = 16_383`; it supports `parse`,
  `from_words`, `concat` (right positions shifted), `strip` and `setweight`
  (`tsvector.rs`). `TsQuery` is
  `Empty | Lexeme | And | Or | Not | Phrase { distance, left, right }`;
  lexemes carry weight restrictions and `prefix`; `matches(&TsVector)`
  implements `@@` with phrase matching over stored positions (`tsquery.rs`).
  Helpers: `plainto_tsquery`, `phraseto_tsquery`, `to_tsquery` and their
  stopword variants.

## 10. Network, money, UUID, XML

- **Network** (`network.rs`): `Inet { address, prefix }` accepts host bits;
  `Cidr { network, prefix }` requires them clear; `MacAddr([u8; 6])` accepts
  `aa:bb:...`, `aa-bb-...` or 12 hex digits. Operations `contains` (`>>=`),
  `contained_by` (`<<`) and `overlaps` (`&&`).
- **Money** (`money.rs`): `Money(i64)` in cents. Parsing accepts `$`, signs,
  commas, decimals, accounting parentheses; rounds beyond two fraction digits
  half away from zero. Arithmetic `checked_add/sub/mul/neg`; `to_numeric`
  (scale 2) and `from_numeric` (via text). `Display` is locale-independent
  `$1,234.56`.
- **UUID** (`uuid.rs`): `Uuid([u8; 16])`, canonical hyphenated, braced or
  32-hex parsing; `new_v4` reads `/dev/urandom`, falling back to a
  non-cryptographic `RandomState` + clock + counter seed; `version`, `variant`.
- **XML** (`xml.rs`): `Xml(String)` stores the original text; `Xml::parse` is a
  minimal well-formedness validator (single root, balanced tags, quoted
  attributes, entity checks, comments, PIs, CDATA); helpers
  `xmlparse_document`, `xml_is_well_formed`.
- **Output settings** (`output.rs`): `DateStyle::{Iso, Sql, Postgres, German}`,
  `DateOrder::{Mdy, Dmy, Ymd}`,
  `IntervalStyle::{Postgres, PostgresVerbose, Iso8601, SqlStandard}`,
  `ByteaOutput::{Hex, Escape}`, with `format_date`, `format_timestamp_tz`,
  `format_interval`, `format_bytea`, `format_float4/8` honouring
  `extra_float_digits`.

## 11. Encoding, collation, pattern matching, text utilities

`rusty_encoding/src/encoding.rs`:

- `Encoding` variants: `Utf8`, `Latin1`, `Win1252`, `Win1251`, `Win1250`,
  `Iso885915` (PostgreSQL `LATIN9`), `Latin2`, `Koi8R`, `SqlAscii`, `Ascii`,
  and `Unsupported(&'static str)` for recognized but unimplemented `EUC_JP`,
  `SJIS`, `BIG5`, `GBK`, `EUC_KR`, `EUC_CN`.
- `NAMEDATALEN = 64`, `MAX_IDENTIFIER_BYTES = 63`; `truncate_identifier` clips
  on a character boundary.
- Conversions: `convert_to_utf8`, `convert_from_utf8`, `is_valid`,
  `char_length`, `octet_length`, `char_length_in`, `clip_to_bytes`,
  `clip_to_chars`.
- UTF-8 validation uses `std::str::from_utf8` and reports the first invalid
  byte offset; unrepresentable characters produce `Unrepresentable`.
- `SQL_ASCII` is byte pass-through: every byte sequence is “valid”, character
  length counts bytes, and conversion to UTF-8 must still produce valid UTF-8.
- Single-byte tables exist for Latin-1 (identity), Windows-1252/1251/1250,
  ISO-8859-15, ISO-8859-2 and KOI8-R.

`rusty_encoding/src/collation.rs` defines the `Collation` trait (`name`,
`compare`, optional `sort_key`, `eq`, `collation_key`) with implementations
`C` (bytewise), `Posix` (alias), `DefaultCollation` (code-point order),
`CaseInsensitive` (ASCII fold), `FullCaseInsensitive` (full Unicode folding),
`LibcCollation` (locale-backed `strcoll_l`/`strxfrm_l` via `rusty_sys`, cached,
falling back to code-point order when the locale is missing) and
`Normalized<C>` (opt-in NFC/NFD/NFKC/NFKD before comparing).

The registry registers `C`, `POSIX`, `default` (aliases `ucs_basic`,
`unicode`), `C.UTF-8`, `en_US.UTF-8`, `case_insensitive` (`ci`),
`unicode_ci` (`casefold`, `full_case_insensitive`) and
`case_insensitive_nfc` (`ci_nfc`). Lookup is case-insensitive but otherwise
exact.

`LIKE`/`ILIKE` (`like.rs`) tokenize the pattern into `AnySequence` (`%`),
`AnyChar` (`_`) and `Literal`, then run a linear dynamic program: O(text ×
pattern) time and O(pattern) memory, with prefix/suffix fast paths and no
backtracking. `ILIKE` uses simple one-character lowercasing plus the supplied
collation.

Case conversion (`case.rs`): `lower`/`upper`, locale variants with
`CaseLocale::{Root, Turkish, Lithuanian}`, context-sensitive Greek final
sigma, `initcap`, full Unicode `case_fold`, `case_fold_eq` and
`case_fold_normalized`.

Normalization (`normalization.rs`): `NormalizationForm::{Nfc, Nfd, Nfkc, Nfkd}`,
table-driven decomposition/composition plus algorithmic Hangul, `normalize`,
`is_normalized` (quick check), `normalize_eq`, and a streaming `Normalizer`
whose buffer is bounded by one starter plus its combining sequence. It is
opt-in; nothing normalizes implicitly.

Fuzzy/text helpers (`text.rs`): `unaccent` (NFD, drop combining marks, NFC,
plus exceptions such as `ß→ss`, `ø→o`, `ł→l`, `æ→ae`), `soundex`, `difference`,
`levenshtein`, `levenshtein_ins_del`, `levenshtein_with_costs`,
`damerau_levenshtein`, trigram `show_trgm`, `similarity`, `word_similarity` and
`to_ascii`.

## 12. Error taxonomy

- `LexError { message, position }` and
  `ParseError { message, position, near }` (SQLSTATE `42601`; `54001` for the
  error budget).
- `TypeError` (`rusty_types/src/error.rs`) covers numeric overflow, scale,
  parse and conversion failures.
- `TypeIoError` carries SQLSTATEs: `22P02` invalid text, `22003` out of range,
  `22001` string too long, `22023` invalid typmod, `22012` division by zero,
  `42804` datum/type mismatch, `42704` unknown OID, `0A000` unsupported.
- `JsonError` carries a byte offset; `JsonPathError` distinguishes parse from
  evaluation errors.
- `EncodingError::{InvalidSequence { offset }, Unrepresentable { character },
  UnsupportedEncoding}`.

## 13. Security properties

- All three crates are safe Rust.
- Every decoder is length-checked: binary type I/O rejects trailing bytes and
  caps array dimensions; JSON nesting is capped at 256; arrays at 256; XML
  validation is bounded.
- Text input cannot panic the lexer or parser; errors carry positions.
- Identifier length is capped (63 bytes) and truncated on character
  boundaries.
- Numeric scale is capped (`MAX_DSCALE`) and division by zero is an error.
- Collation is explicit; no locale is consulted unless `LibcCollation` is
  selected.
- Password handling is not part of these crates.

## 14. Complexity notes

| operation | cost |
|---|---|
| lex/parse | O(input) |
| deparse | O(AST), pretty re-render only when too wide |
| `LIKE`/`ILIKE` | O(n·m) time, O(m) memory |
| `levenshtein*` | O(n·m) time, O(min(n,m)) memory |
| `word_similarity` | O(n² log n) trigram extents |
| JSON parse | O(bytes), depth 256 |
| jsonb canonicalize | O(k log k) per object |
| numeric add/sub | O(limbs) |
| numeric multiply | O(n·m) schoolbook |
| numeric divide | normalized long division |
| numeric sqrt | ≤ 100 Newton rounds |
| TZif lookup | O(log transitions) |
| `Normalizer` | O(input), bounded buffer |
| multirange normalize | O(r log r) |

## 15. Known gaps

- **Parser coverage is partial**: `parse_create` has no branch for
  `CREATE DATABASE`, `EXTENSION`, `MATERIALIZED VIEW`, `PROCEDURE`, `RULE`,
  `SERVER` or `USER MAPPING`, so they are syntax errors
  (`rusty_sql/src/parser.rs:parse_create`).
- **`CREATE TYPE` supports only `AS ENUM`**
  (`rusty_sql/src/parser.rs:parse_create_type`).
- **`ALTER TABLE` supports only `ADD [COLUMN]`, `DROP [COLUMN]`, `RENAME TO`
  and `RENAME [COLUMN] ... TO`** (`rusty_sql/src/parser.rs:parse_alter_table`).
- **No parenthesized join trees in `FROM`**: `(` is always a subquery
  (`rusty_sql/src/parser.rs:parse_from_relation`).
- **`SIMILAR TO` is stored as `LIKE`** and deparses as `LIKE`
  (`rusty_sql/src/parser.rs:parse_like_level`,
  `rusty_sql/src/deparse.rs:Deparser::binary_op`).
- **`TypeIo` lacks `money`, `xml`, `tsvector`, `tsquery`, `jsonpath`,
  `tstzrange` and most multiranges**; unknown OIDs return `42704`
  (`rusty_types/src/typeio.rs`).
- **Multirange binary encoding is unsupported (`0A000`)**, and SQL `NULL`
  cannot be binary-encoded (`rusty_types/src/typeio.rs`).
- **`Datum::Array` and `Datum::Null` have no type OID** (`OID_INVALID`)
  (`rusty_types/src/datum.rs`).
- **`TimestampTz` performs no timezone conversion** and prints only `+00`;
  conversion is a separate API (`rusty_types/src/datetime.rs`,
  `rusty_types/src/timezone.rs`).
- **Date and timestamp have no infinity values** (`rusty_types/src/datetime.rs`).
- **Only five time zones are embedded**; others need a zoneinfo tree
  (`rusty_types/src/embedded_tz.rs`).
- **`jsonb` is stored as canonical JSON text** in `Datum::Jsonb(String)`; the
  binary JSONB format exists only in `typeio.rs` (`rusty_types/src/datum.rs`,
  `rusty_types/src/typeio.rs`).
- **JSONPath `like_regex` rejects groups and alternation**; only flags
  `i`, `s`, `m`, `x` are accepted (`rusty_types/src/jsonpath.rs`).
- **The `jsonpath` value type has no binary I/O** and no `@?`/`@@` operator
  wiring in these crates (`rusty_types/src/typeio.rs` has no `OID_JSONPATH`
  arm).
- **Multi-byte encodings are recognized by name but unsupported**; conversion
  returns `UnsupportedEncoding` (`rusty_encoding/src/encoding.rs`).
- **`LibcCollation` silently falls back to code-point ordering** when the
  locale is missing (`rusty_encoding/src/collation.rs`).
- **No implicit Unicode normalization anywhere** (`rusty_encoding/src/normalization.rs`,
  `rusty_encoding/src/collation.rs`).
- **`tsvector`/`tsquery` have no dictionary, parser or configuration
  machinery**, and stopword lists default to empty
  (`rusty_types/src/tsquery.rs`).
- **XML is a well-formedness validator only**; no infoset, XPath or XSLT
  (`rusty_types/src/xml.rs`).

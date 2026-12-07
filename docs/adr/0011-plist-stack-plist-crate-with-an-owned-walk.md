# Plist: the plist crate renders, an owned quick-xml walk parses, edits splice

XML property lists join TOML, YAML, and JSON behind the adapter contract
(ADR-0002), as an optional `plist` Cargo feature that is off by default.
Only the XML dialect is supported. Binary plists are not text, so they
fail when the file is read, and they never reach the adapter.

For writing we chose the **`plist`** crate (ebarnard/rust-plist). It is the
Rust ecosystem's plist library by a wide margin: more than 100 million
downloads, regular releases, and Apple-compatible output (prologue,
doctype, tab indentation, entity escaping). `serialize` is its XML writer.
Every value a template or an edit writes is a fragment from the same
writer, so a seeded file, a generated template, and an edited file use one
spelling.

`plist` cannot do three things the contract needs. Its events carry no byte
positions (its `FilePosition` is crate-private), its reader drops XML
comments, and its writer cannot emit them. So **parse is a clapfig-owned
walk** over `quick-xml` events, the parser `plist` is built on, pinned to
the series `plist` uses so the dependency tree holds one XML parser. One
walk emits the `Value` tree and the span index together. That is
ADR-0007's reasoning for JSON: locating keys after a `plist` parse would be
the two-walk desync ADR-0005 forbids.

**Edits splice the source at the span index.** Replacing a value swaps its
element's byte range. Creating a key inserts `<key>` and its value (with any
missing parents as nested dicts) before the parent's `</dict>`, at the
file's own indentation step. Unsetting removes the `<key>` through the end
of its value, taking the whole lines when the entry has them to itself.
Everything outside the edited range is kept byte for byte, comments
included. That is stronger than JSON's normalizing re-render and needs no
patch library, because XML elements have exact ends. As with YAML, each
edit re-parses its result and requires the requested tree, so a splice
that would not read back refuses with a typed error and the file is not
written.

## Mapping rules

| Construct | Plist | Owned model |
| --- | --- | --- |
| `<string>` / `<integer>` / `<real>` / `<true/>` / `<false/>` / `<array>` / `<dict>` | direct | the matching variant |
| `<integer>` outside `i64` (decimal or `0x` hex) | error | `Integer(i64)` |
| `<real>` | any `f64` literal; `nan` / `inf` spellings read as non-finite; a finite literal that overflows is an error | `Float(f64)` |
| `<date>` | an RFC 3339 instant with an offset | offset `Datetime` |
| datetime, written | a `Z` offset datetime writes as `<date>`; local forms and other offsets write as `<string>` in the TOML lexical form, coerced back by the schema | `Datetime`, four forms |
| `<data>` | error: the value model holds no byte strings | — |
| text with `\r` or a C0 control other than tab and line feed | refused when written: XML 1.0 cannot carry it unchanged | — |
| XML comments, declaration, doctype, processing instructions | skipped at parse | — |

Writing a non-UTC offset as a string keeps the value exact. Writing it as a
UTC `<date>` would keep the instant but change the `Datetime` that reads
back.

## Templates

Documentation is native `<!-- -->` comments. A defaultless leaf is a
commented one-line `<key>…</key> <value>`. Examples for arrays, maps, and
tagged variants are XML blocks whose `<!--` and `-->` markers sit on lines
of their own, so deleting those two lines uncomments the example. XML
comments cannot contain `--`. In prose the pair is split with a space; in
commented XML the second dash becomes `&#45;`, which reads back as `-` once
the example is uncommented.

## Considered options

- `apple-plist`: also covers the binary and OpenStep dialects, but it was
  first published in mid-2026 and has a few hundred downloads.
- `plist` alone with lossy edits (parse, modify, re-serialize): every
  `config set` would drop the comments the generated template writes.
  ADR-0002 rejected that degradation.
- `plist` alone, with edits refused and an empty span index: no carets on
  errors and no `config set` for plist files, while the owned walk costs
  about as much as JSON's.

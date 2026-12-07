# Layered Configuration

Clapfig merges configuration from multiple sources — compiled defaults, config
files, environment variables, and programmatic overrides — into a single typed
struct. This guide covers how layers work, how to control file discovery and
merge behavior, and common patterns.

## Layer precedence

By default, layers are merged in this order (later wins):

```text
Compiled defaults     #[clapfig(default = ...)]
       ↑ overridden by
Config files          search paths in order, later paths win
       ↑ overridden by
Environment vars      PREFIX__KEY
       ↑ overridden by
URL query params      .url_query()          (requires "url" feature)
       ↑ overridden by
Overrides             .cli_override()
```

Every layer is **sparse** — you only specify the keys you want to override.
Unset keys fall through to the layer below.

### Customizing layer order

```rust
use clapfig::{Clapfig, Layer};

let config: AppConfig = Clapfig::typed::<AppConfig>()
    .app_name("myapp")
    .layer_order(vec![Layer::Env, Layer::Files, Layer::Cli])
    .load()?;
```

Layers listed later override earlier ones. Omitting a layer excludes it
entirely — the example above makes files override env vars (reversed from the
default).

## File discovery — search paths

`search_paths()` accepts a list of `SearchPath` variants in priority-ascending
order (last = highest priority):

| Variant               | Resolves to                                   | Use case                                       |
| --------------------- | --------------------------------------------- | ---------------------------------------------- |
| `Platform`            | OS config dir (XDG, `~/Library/...`, AppData) | User-level settings                            |
| `Home(".myapp")`      | `$HOME/.myapp/`                               | Cross-platform dotfile convention              |
| `Cwd`                 | Working directory                             | Project-local config                           |
| `Path(path)`          | Explicit directory                            | System defaults (`/etc/myapp/`), test fixtures |
| `Ancestors(boundary)` | Walk up from CWD                              | `.editorconfig`-style per-directory config     |

Missing files are silently skipped — listing a search path is a suggestion,
not a requirement.

### Ancestor walks

`SearchPath::Ancestors(boundary)` walks up the directory tree from the working
directory, expanding into multiple directories (shallowest first, CWD last =
highest priority). The `Boundary` controls how far:

- **`Boundary::Root`** — walk to the filesystem root.
- **`Boundary::Marker(".git")`** — stop at the first directory containing
  `.git`. The marker directory **is** included in the search.

```rust
use clapfig::{SearchPath, Boundary};

// Find configs anywhere between CWD and the repo root
SearchPath::Ancestors(Boundary::Marker(".git"))

// Walk all the way up
SearchPath::Ancestors(Boundary::Root)
```

## File names and formats — the file-name contract

Within each search directory, what clapfig looks *for* is controlled by the
naming mode and the enabled formats:

### Exact name — `.file_name("myapp.toml")`

Only files with this precise name are considered, and the name's extension
selects the single enabled format. An extensionless name (an rc file) parses
as TOML; an extension no format claims errors at load time. This is the
default mode (`{app_name}.toml`), so TOML-only apps need no configuration.

### Stem + enabled formats — `.file_stem("myapp")` and `.formats([...])`

```rust
let config: AppConfig = Clapfig::typed::<AppConfig>()
    .app_name("myapp")
    .file_stem("myapp")
    .formats(["toml", "yaml", "json"])
    .load()?;
```

Discovery probes `<stem>.<ext>` across the enabled formats' extensions in
every search directory (`myapp.toml`, `myapp.yaml`/`myapp.yml`,
`myapp.json` above). The contract:

- **Formats are opt-in and ordered** (canonical names: `"toml"`, `"yaml"`,
  `"json"`). With no `.formats(...)` call the default is TOML only — never
  inferred from compiled-in cargo features. An unknown name, an empty list,
  or a repeated name errors at load time.
- **Same-directory conflicts are hard errors.** More than one same-stem
  match in one directory (e.g. `myapp.toml` and `myapp.json` side by side)
  fails with an error naming both files — no silent precedence, no merging
  of same-stem siblings. Across directories, normal layering applies: each
  directory contributes at most one file.
- **The first enabled format is the preferred format.** `config gen` with no
  output path renders it, and `config set` against a scope with no existing
  file creates `<stem>.<preferred extension>` seeded from the generated
  template. When exactly one same-stem file exists, `set` edits that file in
  its own format.
- **Explicit paths pick by extension.** Persist scopes with exact names
  and `config gen --output` select their format by the path's extension,
  independent of the enabled list.

`.file_name()` and `.file_stem()` are mutually exclusive — the last call
wins.

### One meaning across formats

A config file means the same thing whatever its format: identical schema
validation and strict-mode accept/reject decisions. Unknown-key and
`InvalidValue` errors locate the token from byte spans in TOML, YAML, JSON,
and plist. Values follow the TOML baseline; notably, **datetimes in YAML
and JSON are written as strings** (plist writes UTC datetimes as `<date>`
and every other datetime form as a string)
using TOML's four datetime spellings (offset date-time, local date-time,
local date, local time). Parsing never guesses at types — a string becomes a
datetime only when the schema declares the field as one (so YAML's implicit
typing folklore, like `no` becoming a boolean, does not apply).

## File resolution — search modes

`search_mode()` controls what happens when multiple config files are found:

### `SearchMode::Merge` (default)

Deep-merges all files. Each file is a sparse overlay — later files override
earlier ones key by key. Use this when configs are additive:

```text
~/.config/myapp/myapp.toml    → host = "0.0.0.0", port = 8080
./myapp.toml                  → port = 3000
```

Result: `host = "0.0.0.0"` (from platform), `port = 3000` (from cwd).

### `SearchMode::FirstMatch`

Uses only the single highest-priority file found. Use this when configs are
self-contained and should not layer — a formatter whose project config
replaces the user config entirely.

The priority ordering is the same in both modes. Switching between them never
requires reordering your search paths.

## Environment variables

With `env_prefix("MYAPP")` (or derived from `app_name("myapp")`):

| Env var                | Config key     |
| ---------------------- | -------------- |
| `MYAPP__HOST`          | `host`         |
| `MYAPP__DATABASE__URL` | `database.url` |

`__` (double underscore) separates nesting levels. Single `_` within a segment
is literal. Segments are lowercased to match Rust field names.

Values are parsed heuristically: `true`/`false` → bool, then integer, then
float, then string. For exact control, use serde's
`#[serde(deserialize_with = ...)]` on the field.

Disable env entirely with `.no_env()`.

## Programmatic overrides

`.cli_override()` and `.cli_overrides_from()` inject values at the `Cli`
layer (highest priority by default):

```rust
// Manual mapping for nested keys
builder.cli_override("database.url", cli.db_url.clone())

// Auto-match: serializes the struct, keeps only matching keys
builder.cli_overrides_from(&cli_struct)
```

`cli_overrides_from` is useful with clap: pass your entire CLI args struct and
non-config fields are silently ignored.

`.cli_override_str(key, raw)` takes a raw string and parses it with the same
scalar rule the environment layer uses (bool, then integer, then float, then
string), for a `--set key=value` style flag. `.cli_override()` takes a typed
value and never parses.

## Key naming — kebab-case keys

By default, keys in config files and overrides must match the Rust field name
exactly (`pool_size`, not `pool-size`). Opt into kebab-case acceptance with
`.normalize_keys(true)`:

```rust
let config: AppConfig = Clapfig::typed::<AppConfig>()
    .app_name("myapp")
    .normalize_keys(true)
    .load()?;
```

With this enabled, every key clapfig sees — keys in config files, dotted keys in
`cli_override()` / `cli_overrides_from()`, URL query parameter keys — has its
`-` characters rewritten to `_` before validation, merging, and deserialization.
So all of the following map to the same `database.pool_size` field:

```toml
# config file
[database]
pool-size = 10    # ← works with normalize_keys(true)
pool_size = 10    # ← always works
```

```rust
// CLI overrides
builder.cli_override("database.pool-size", Some(10));
builder.cli_override("database.pool_size", Some(10));
```

Strict-mode validation still flags genuine unknown keys; the error message
reports them in their normalized form, but the line-number snippet still
points at the user's original line in the file.

The generated template (`config gen`) follows the same presentation: with
`.normalize_keys(true)`, keys and section headers are emitted in
kebab-case so the template matches what your users will type. Doc
comments and values are never rewritten. The generated JSON Schema
(`config schema`, `artifacts()`) declares both spellings of each multiword
key, matching what the loader accepts: an external validator takes the
kebab-case template generated beside it and the snake_case file a user
wrote by hand, and — as loading does — refuses a document holding both
spellings of one key.

One schema shape cannot be paired with normalization at all: one that
*declares* a key with a `-` in it (a `rename_all = "kebab-case"` struct, say).
Normalization rewrites that `-` to `_` on the way in, so no written spelling
reaches the field. Everything that generates under those names refuses such a
builder with `ClapfigError::UnreachableNormalizedKey` instead of generating
under names it would then reject — `config gen`, `config schema`,
`artifacts()`, and `config set` against a scope file that does not exist yet,
which seeds that file from the same template (nothing is written when it
refuses). Declare the key in snake_case (the template still writes kebab), or
leave `normalize_keys` off.

Environment variables are unaffected — shells dislike `-` in variable names,
and the env layer already lower-cases segments and treats `__` as the nesting
separator.

## Persistence — where writes go

`persist_scope()` names a target for `config set` and `config unset`:

```rust
let builder = Clapfig::typed::<AppConfig>()
    .app_name("myapp")
    .persist_scope("local", SearchPath::Cwd)
    .persist_scope("global", SearchPath::Platform);
```

The first scope is the default. Users select others with `--scope`:

```sh
myapp config set port 9090 --scope global
```

Scope paths are automatically added to the search path list, so persisted
values are always discoverable during `load()`.

## Post-merge validation

Structural validation (known keys, required fields, correct types) is handled
by the schema's type checks and strict mode. For semantic constraints that
need the final merged config, use `post_validate`:

```rust
let config: AppConfig = Clapfig::typed::<AppConfig>()
    .app_name("myapp")
    .post_validate(|c| {
        if c.port < 1024 {
            return Err(format!("port {} is below 1024", c.port));
        }
        if c.tls_enabled && c.tls_cert_path.is_none() {
            return Err("tls_enabled requires tls_cert_path".into());
        }
        Ok(())
    })
    .load()?;
```

The hook runs after all layers have been merged and type-validated during
`load()` and resolver calls. `config set` and `config unset` also run it
against the candidate merged configuration and write only after it accepts
the result. Merged `config get` and `config list` skip the semantic hook so
users can inspect a policy-invalid configuration before repairing it.
Rejections become `ClapfigError::PostValidationFailed`.

## Common patterns

### Global + local config

```rust
Clapfig::typed::<AppConfig>()
    .app_name("myapp")
    .search_paths(vec![
        SearchPath::Platform,   // ~/.config/myapp/myapp.toml (global)
        SearchPath::Cwd,        // ./myapp.toml (local, wins)
    ])
    .persist_scope("local", SearchPath::Cwd)
    .persist_scope("global", SearchPath::Platform)
    .load()?;
```

### No env vars, no files — just defaults + overrides

```rust
Clapfig::typed::<AppConfig>()
    .app_name("myapp")
    .no_env()
    .search_paths(vec![])
    .cli_override("port", Some(9090))
    .load()?;
```

### Per-project config with repo boundary

```rust
Clapfig::typed::<AppConfig>()
    .app_name("myapp")
    .search_paths(vec![
        SearchPath::Platform,
        SearchPath::Ancestors(Boundary::Marker(".git")),
    ])
    .load()?;
```

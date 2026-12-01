# bookmarks (example nash plugin)

An example `.nap` plugin for `nash` that adds named directory bookmarks, tab
completion, an alias, and a `chpwd_functions` hook.

## Contents

- `plugin.toml` — plugin metadata (`name`, `version`, `description`, `entry`, `min_nash`)
- `init.nash` — entrypoint sourced automatically when an interactive `nash` session starts
- `lib/store.nash` — helper library sourced via `$NASH_PLUGIN_DIR/lib/store.nash`

## Install and use

Install the packaged archive with `nashed`:

```sh
nashed plugin install examples/plugins/bookmarks.nap
```

Start a new interactive `nash` session and use the commands:

```sh
cd /tmp
mark tmpdir
cd /
marks          # or: bm
jump tmpdir
echo "$NASH_BOOKMARK_ACTIVE"
unmark tmpdir
```

Manage the plugin with `nashed`:

```sh
nashed plugin list
nashed plugin info bookmarks
nashed plugin disable bookmarks
nashed plugin enable bookmarks
nashed plugin remove bookmarks
```

## Repackaging as `.nap`

A `.nap` file is a regular ZIP archive renamed to `.nap`. You can build it with
`nashed`:

```sh
nashed plugin pack examples/plugins/bookmarks examples/plugins/bookmarks.nap
```

Or with standard `zip`:

```sh
(cd examples/plugins/bookmarks && zip -r ../bookmarks.nap .)
```

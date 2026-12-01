# mkAtticPush

`mkAtticPush` creates a Nix app that pushes store paths to Attic using an ephemeral credential file. It can publish explicit paths, optionally including their closures, and every recursively locked source path returned by `nix flake archive`.

## Example

```nix
apps.push-cache = harbor-rs.lib.mkAtticPush {
  inherit pkgs;
  adapter = infra.harborAdapter;
  paths = [ self.packages.${system}.default ];
};

apps.push-flake-inputs = harbor-rs.lib.mkAtticPush {
  inherit pkgs;
  adapter = infra.harborAdapter;
  flake = ".";
};
```

Run it with:

```bash
nix run .#push-cache
nix run .#push-flake-inputs
```

The generated script expects the token environment variable described by the adapter, defaulting to `ATTIC_TOKEN`. It never runs `attic login`; its mode-0600 Attic configuration is removed on exit. Set `HARBOR_ATTIC_MANIFEST` to retain the sorted path manifest outside the temporary directory.

To publish exact build outputs from CI, set `HARBOR_ATTIC_ROOTS_FILE` to a
file with one `/nix/store/...` output path per line. The file may supplement
`paths` and `flake` or be the only source; for a file-only app, omit both
arguments. Like `paths`, file roots include their closures by default. Set
`closures = false` to publish only the listed outputs. The app rejects invalid
or empty root files before overwriting the output manifest.

The app scans the local store only if `HARBOR_ATTIC_BUILT_PATHS=1`. Use that
option only on ephemeral CI runners.

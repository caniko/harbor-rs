{pkgs}: let
  inherit (pkgs) lib sccache;
in
  # A killed rustc must not permanently drain the shared daemon's jobserver
  # (mozilla/sccache#2874). Only Harbor's pinned release needs this backport.
  if lib.versionAtLeast sccache.version "0.21.0"
  then sccache
  else
    assert lib.assertMsg (sccache.version == "0.18.0")
    "harbor-rs: no jobserver backport for sccache ${sccache.version}; use sccache >= 0.21.0";
      sccache.overrideAttrs (old: {
        patches = (old.patches or []) ++ [../patches/sccache-jobserver-replace-leaked-pool.patch];
      })

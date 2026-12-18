{pkgs}:
# The user daemon is one sccache server shared by every build of a user for
# hours. Upstream sccache 0.21.0 includes the fix for mozilla/sccache#2874
# (replacing the jobserver pool when a compiler sharing it dies by signal or
# cancellation), superseding patches/sccache-jobserver-replace-leaked-pool.patch.
assert pkgs.lib.assertMsg (pkgs.lib.versionAtLeast pkgs.sccache.version "0.21.0")
"harbor-rs: sccache-user-daemon requires sccache >= 0.21.0 (mozilla/sccache#2874 fix), got ${pkgs.sccache.version}";
  pkgs.sccache

# Generic release artifact constructors.
#
# The artifact layer deliberately does not know about Codeberg or Simit.  It
# produces deterministic, flat Nix outputs plus a small passthru descriptor;
# Simit consumes the conventional release-bundle output in its Forgejo job.
{
  pkgs,
  timezone ? throw "harbor-rs: archive builders require harbor-meta.lib.timezone",
}: let
  lib = pkgs.lib;
  inherit (lib) concatStringsSep escapeShellArg optionalString;
  common = import ./release-common.nix {inherit lib;};
  inherit (common) expectedMachine require requireString staticElfValidation deterministicTarFlags;

  descriptor = {
    pname,
    version,
    name,
    kind,
    format,
    system ? null,
    rustTarget ? null,
    validation ? "none",
    consumable ? false,
    files ? [name],
  }:
    assert lib.assertMsg (builtins.isString pname && pname != "") "harbor-rs: release pname must be a non-empty string";
    assert lib.assertMsg (builtins.isString version && version != "") "harbor-rs: release version must be a non-empty string"; {
      schemaVersion = 2;
      inherit pname version name kind format system rustTarget validation consumable files;
    };

  # `binaries` lists archive-relative executable paths for cargo-binstall; it
  # stays out of the published descriptor.
  artifactPassthru = meta: binaries: {
    passthru = {
      rsHarborReleaseArtifact = meta;
      rsHarborReleaseBinaries = binaries;
    };
  };

  mkFile = {
    pname,
    version,
    name,
    source,
    sourcePath ? null,
    kind ? "opaque",
    format ? "raw",
    system ? null,
    rustTarget ? null,
    validation ? "none",
    consumable ? false,
    executable ? false,
    binaries ? null,
  }: let
    fileName = requireString "artifact name" name;
    sourceValue = require "artifact source" source;
    meta = descriptor {
      inherit pname version;
      name = fileName;
      inherit kind format system rustTarget validation consumable;
    };
    sourceArg =
      if sourcePath == null
      then "${sourceValue}"
      else "${sourceValue}/${sourcePath}";
  in
    pkgs.runCommand "${pname}-${version}-${fileName}-release-artifact" (artifactPassthru meta binaries) ''
      set -euo pipefail
      mkdir -p "$out"
      test -f ${escapeShellArg sourceArg}
      install -m${
        if executable
        then "0755"
        else "0644"
      } ${escapeShellArg sourceArg} "$out/${fileName}"
    '';

  mkArchive = {
    pname,
    version,
    name,
    package,
    entries ? {},
    directories ? [],
    format ? "tar.gz",
    kind ? "binary",
    system ? null,
    rustTarget ? null,
    validation ? "none",
    consumable ? false,
    archiveTimezone ? "UTC",
  }: let
    archiveName = requireString "archive name" name;
    timezoneEnv = timezone.mkEnvironment {
      inherit pkgs;
      timeZone = archiveTimezone;
    };
    packageValue = require "archive package" package;
    entryNames = builtins.attrNames entries;
    directorySpecs = map (directory: let
      spec =
        if builtins.isString directory
        then {source = directory;}
        else directory;
      source = spec.source;
      relativeSource = builtins.isString source;
    in
      assert lib.assertMsg (!relativeSource || common.validRelativePath source) "harbor-rs: invalid release directory source '${source}'";
        spec
        // {
          destination =
            spec.destination or (
              if relativeSource
              then source
              else baseNameOf (toString source)
            );
          source =
            if relativeSource
            then "${packageValue}/${source}"
            else source;
        })
    directories;
    directoryNames = map (spec: spec.destination) directorySpecs;
    validMode = mode: builtins.isString mode && builtins.match "0[0-7][0-7][0-7]" mode != null;
    directorySources = lib.concatMapStringsSep "\n" ({
      source,
      destination,
      fileMode ? "0644",
      dirMode ? "0755",
      executablePaths ? [],
      preserveExecutable ? true,
    }:
      assert lib.assertMsg (common.validRelativePath destination) "harbor-rs: invalid release directory destination '${destination}'";
      assert lib.assertMsg (lib.count (common.pathsOverlap destination) (entryNames ++ directoryNames) == 1) "harbor-rs: release directory '${destination}' overlaps another destination";
      assert lib.assertMsg (validMode fileMode && validMode dirMode) "harbor-rs: release directory '${destination}' has an invalid mode";
      assert lib.assertMsg (lib.all common.validRelativePath executablePaths) "harbor-rs: invalid executable path in release directory '${destination}'"; ''
        directory="$stage"/${escapeShellArg destination}
        mkdir -p -- "$directory"
        cp -R -P --preserve=mode --no-preserve=ownership,timestamps -- ${escapeShellArg "${source}/."} "$directory"
        ${
          if preserveExecutable
          then ''
            find "$directory" -type f \( \
              -perm /111 -exec chmod 0755 -- {} + -o \
              ! -perm /111 -exec chmod ${escapeShellArg fileMode} -- {} + \
            \)
          ''
          else ''
            find "$directory" -type f -exec chmod ${escapeShellArg fileMode} -- {} +
          ''
        }
        ${optionalString (executablePaths != []) ''
          for executable in ${lib.escapeShellArgs executablePaths}; do
            target="$directory/$executable"
            if ! test -f "$target" || ! test "$(realpath --relative-to="$directory" -- "$target")" = "$executable"; then
              printf 'release directory executable is not a regular file: %s\n' "$target" >&2
              exit 1
            fi
            chmod 0755 -- "$target"
          done
        ''}
        find "$directory" -type d -exec chmod ${escapeShellArg dirMode} -- {} +
      '')
    directorySpecs;
    executableEntry = name: let
      entry = entries.${name};
    in
      builtins.isString entry || lib.mod (lib.toInt (builtins.substring 1 1 (entry.mode or "0644"))) 2 == 1;
    entryArgs = concatStringsSep " " (map escapeShellArg entryNames);
    entrySources = common.stageFiles {
      root = "$stage";
      files = lib.mapAttrs (_: entry: let
        spec =
          if builtins.isString entry
          then {
            source = entry;
            mode = "0755";
          }
          else entry;
        source = spec.source;
      in
        spec
        // {
          source =
            if builtins.isString source && !(lib.hasPrefix "/" source)
            then "${packageValue}/${source}"
            else source;
        })
      entries;
    };
    meta = descriptor {
      inherit pname version;
      name = archiveName;
      files = [archiveName];
      inherit kind format system rustTarget validation consumable;
    };
    validationScript =
      if validation == "static-elf"
      then
        assert lib.assertMsg (system != null) "harbor-rs: static-elf artifacts require system";
        assert lib.assertMsg (entryNames != []) "harbor-rs: static-elf validation requires declared entries"; ''
          for binary in ${entryArgs}; do
            ${staticElfValidation {
            readelf = "readelf";
            grep = "grep";
            path = "\"$stage/$binary\"";
            machine = expectedMachine {inherit system;};
          }}
          done
        ''
      else "";
    archiveCommand =
      if format == "tar.gz"
      then ''tar ${deterministicTarFlags} --mtime='@0' -czf "$out/${archiveName}" -C "$stage" .''
      else if format == "zip"
      then
        if directories == []
        then ''cd "$stage" && find . -type f -print | LC_ALL=C sort | zip -X -q "$out/${archiveName}" -@''
        else ''cd "$stage" && find . -mindepth 1 -print0 | LC_ALL=C sort -z | xargs -0 zip -X -y -q "$out/${archiveName}"''
      else throw "harbor-rs: unsupported release archive format '${format}'";
  in
    assert lib.assertMsg (entryNames != [] || directories != []) "harbor-rs: release archive requires entries or directories";
    assert builtins.seq entrySources (builtins.seq directorySources (builtins.seq validationScript true));
      pkgs.runCommand "${pname}-${version}-${archiveName}-release-artifact" ((artifactPassthru meta (lib.filter executableEntry entryNames))
        // timezoneEnv.env
        // {
          nativeBuildInputs = [pkgs.binutils pkgs.coreutils pkgs.findutils pkgs.gnugrep pkgs.gnutar pkgs.gzip pkgs.zip];
        }) ''
        set -euo pipefail
        stage="$TMPDIR/stage"
        ${timezoneEnv.validationScript}
        umask 022
        mkdir -p "$stage"
        ${entrySources}
        ${directorySources}
        ${validationScript}
        # ZIP cannot represent the Unix epoch; normalize all formats to its
        # minimum timestamp before archiving. Tar still uses --mtime=@0.
        find "$stage" -exec touch -h -t 198001010000.00 {} +
        mkdir -p "$out"
        ${archiveCommand}
      '';

  mkReleaseBundle = {
    pname,
    version,
    artifacts,
    binstallTagPrefix ? "",
  }: let
    artifactValues = builtins.attrValues artifacts;
    descriptors = map (artifact:
      if builtins.isAttrs artifact && artifact ? rsHarborReleaseArtifact
      then artifact.rsHarborReleaseArtifact
      else {
        schemaVersion = 2;
        name = builtins.baseNameOf (toString artifact);
        kind = "opaque";
        format = "directory";
        system = null;
        rustTarget = null;
        validation = "none";
        consumable = false;
        files = [];
      })
    artifactValues;
    descriptorNames = map (artifact: artifact.name) descriptors;
    binstall = import ./binstall.nix {inherit lib;};
    binstallArchives = binstall.binaryArchives (lib.zipListsWith (descriptor: artifact:
        descriptor // {binaries = artifact.rsHarborReleaseBinaries or null;})
      descriptors
      artifactValues);
    manifest = builtins.toJSON {
      schemaVersion = 2;
      inherit pname version;
      artifacts = descriptors;
    };
    artifactArgs = concatStringsSep " " (map (artifact: escapeShellArg (toString artifact)) artifactValues);
  in
    assert lib.assertMsg
    (builtins.length descriptorNames == builtins.length (lib.unique descriptorNames))
    "harbor-rs: release bundle artifact names must be unique";
      pkgs.runCommand "${pname}-${version}-release-bundle" {
        nativeBuildInputs = [pkgs.coreutils pkgs.findutils pkgs.gnugrep pkgs.jq];
        passthru.rsHarborReleaseBundle = true;
        passthru.binstallArchives = binstallArchives;
        passthru.binstall = binstall.mkBinstallMetadata {
          inherit version;
          archives = binstallArchives;
          tagPrefix = binstallTagPrefix;
        };
      } ''
        set -euo pipefail
        mkdir -p "$out"
        for artifact in ${artifactArgs}; do
          while IFS= read -r file; do
            name="$(basename "$file")"
            test ! -e "$out/$name" || {
              echo "harbor-rs: release bundle asset collision: $name" >&2
              exit 1
            }
            cp -L "$file" "$out/$name"
          done < <(find -L "$artifact" -mindepth 1 -maxdepth 1 -type f -print | LC_ALL=C sort)
        done
        cat > "$out/${pname}-${version}-release-manifest.json" <<'MANIFEST'
        ${manifest}
        MANIFEST
        ${pkgs.jq}/bin/jq -e --arg name ${escapeShellArg pname} --arg version ${escapeShellArg version} \
          '(.schemaVersion == 2) and (.pname == $name) and (.version == $version) and (.artifacts | length > 0)' \
          "$out/${pname}-${version}-release-manifest.json" >/dev/null
      '';
in {
  inherit mkFile mkArchive mkReleaseBundle;
  mkReleaseArtifact = mkFile;
  mkReleaseArchive = mkArchive;
}

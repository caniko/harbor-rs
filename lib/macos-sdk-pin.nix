# Recover the derivation context of an SDK already published to the store or Attic.
{
  system,
  sdkVersion,
  outputHash,
  storePath,
  context,
}: let
  sdk = derivation {
    inherit system outputHash;
    name = "macosx-sdk-${sdkVersion}";
    builder = "/bin/sh";
    args = [
      "-c"
      ''
        echo 'harbor-rs.${context}: macOS SDK is missing. Add the harbor-macos-sdk Attic cache as a substituter or supply an SDK explicitly.' >&2
        exit 1
      ''
    ];
    outputHashMode = "recursive";
    outputHashAlgo = "sha256";
  };
in
  if sdk.outPath != toString storePath
  then
    throw ''
      harbor-rs.${context}: reconstructed macOS SDK resolves to
        ${sdk.outPath}
      but the SDK pin names
        ${toString storePath}
      Ensure the SDK version, output hash and store path match.''
  else sdk

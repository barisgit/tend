{ lib, stdenv, swift, darwin }:
stdenv.mkDerivation {
  pname = "tend-restore";
  version = "1.0";
  src = ./.;
  nativeBuildInputs = [ swift darwin.autoSignDarwinBinariesHook ];
  dontConfigure = true;
  dontBuild = true;
  installPhase = ''
    runHook preInstall
    sh build.sh "$out/Applications" -target ${stdenv.hostPlatform.swift.triple}
    runHook postInstall
  '';
  meta.platforms = lib.platforms.darwin;
}

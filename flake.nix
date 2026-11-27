{
  description = "greenpoint: when a failing slice of tests passes, commit only the paths that slice owns";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "x86_64-darwin" "aarch64-darwin" ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in
    {
      packages = forAllSystems (pkgs:
        let
          greenpoint = pkgs.rustPlatform.buildRustPackage {
            pname = "greenpoint";
            version = "0.1.0";
            src = pkgs.lib.fileset.toSource {
              root = ./.;
              fileset = pkgs.lib.fileset.unions [ ./Cargo.toml ./Cargo.lock ./clippy.toml ./src ./tests ];
            };
            cargoLock.lockFile = ./Cargo.lock;
            nativeBuildInputs = [ pkgs.makeWrapper ];
            nativeCheckInputs = [ pkgs.git ];
            preCheck = ''
              export HOME=$TMPDIR
            '';
            postInstall = ''
              wrapProgram $out/bin/greenpoint --prefix PATH : ${pkgs.lib.makeBinPath [ pkgs.git ]}
            '';
            meta = {
              description = "Commit only a test slice's own paths when it turns green";
              license = pkgs.lib.licenses.mit;
              mainProgram = "greenpoint";
            };
          };
        in
        { inherit greenpoint; default = greenpoint; });
    };
}

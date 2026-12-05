{
  description = "Carta terminal mail client";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

  outputs = { nixpkgs, ... }:
  let
    forEachSystem = nixpkgs.lib.genAttrs nixpkgs.lib.systems.flakeExposed;
    manifest = builtins.fromTOML (builtins.readFile ./Cargo.toml);
    mailTools = pkgs: with pkgs; [
      afew
      isync
      msmtp
      notmuch
      pandoc
      python3
    ];
  in
  {
    packages = forEachSystem (
      system:
      let
        pkgs = nixpkgs.legacyPackages.${system};
      in
      {
        default = pkgs.rustPlatform.buildRustPackage {
          pname = manifest.package.name;
          inherit (manifest.package) version;
          src = pkgs.lib.cleanSource ./.;
          cargoLock = {
            lockFile = ./Cargo.lock;
            outputHashes."umux-0.1.0" = "sha256-d2s9KaOa9uhV59r6cKB6tcn1B7XMzsKAssDF+2yUlKM=";
          };

          nativeBuildInputs = [ pkgs.makeWrapper ];
          nativeCheckInputs = [ pkgs.notmuch ];

          postInstall = ''
            wrapProgram "$out/bin/carta" --suffix PATH : "${pkgs.lib.makeBinPath (mailTools pkgs)}"
          '';

          meta.mainProgram = "carta";
        };
      }
    );

    devShells = forEachSystem (
      system:
      let
        pkgs = nixpkgs.legacyPackages.${system};
      in
      {
        default = pkgs.mkShell {
          packages = mailTools pkgs ++ (with pkgs; [
            cargo
            clippy
            neovim
            rustc
            rustfmt
          ]);
        };
      }
    );
  };
}

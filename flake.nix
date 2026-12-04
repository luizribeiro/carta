{
  description = "Carta development shell";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

  outputs = { nixpkgs, ... }: {
    devShells = nixpkgs.lib.genAttrs nixpkgs.lib.systems.flakeExposed (
      system:
      let
        pkgs = nixpkgs.legacyPackages.${system};
      in
      {
        default = pkgs.mkShell {
          packages = with pkgs; [
            afew
            cargo
            clippy
            isync
            msmtp
            notmuch
            pandoc
            rustc
            rustfmt
          ];
        };
      }
    );
  };
}

{
  description = "posthaste";

  inputs = {
    theor-project.url = "github:theoryzhenkov/repo.nix_project";
    # Stalwart 0.15.5 with the CLI that belongs to it. Later nixpkgs ship only a
    # 2.x CLI, which cannot import the fixture maildir.
    nixpkgs-stalwart.url = "github:NixOS/nixpkgs/b12141ef619e0a9c1c84dc8c684040326f27cdcc";
  };

  outputs =
    {
      self,
      theor-project,
      nixpkgs-stalwart,
    }:
    theor-project.lib.mkProject {
      inherit self;
      families = [
        "rust"
        "sops"
      ];
      shell =
        args:
        import ./nix/shell.nix (
          args // { inherit (nixpkgs-stalwart.legacyPackages.${args.system}) stalwart; }
        );
    };
}

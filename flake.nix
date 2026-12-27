{
  description = "posthaste";

  inputs.theor-project.url = "github:theoryzhenkov/repo.nix_project";

  outputs =
    { self, theor-project }:
    theor-project.lib.mkProject {
      inherit self;
      families = [
        "rust"
        "sops"
      ];
      shell = import ./nix/shell.nix;
    };
}

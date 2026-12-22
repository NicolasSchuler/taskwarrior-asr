{
  description = "Turn speech or typed text into Taskwarrior tasks and findings, filed under the Git repo you're in";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
  };

  outputs = { self, nixpkgs }:
    let
      systems = [
        "aarch64-darwin"
        "x86_64-darwin"
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f system nixpkgs.legacyPackages.${system});
      cargoToml = builtins.fromTOML (builtins.readFile ./Cargo.toml);
    in
    {
      packages = forAllSystems (_system: pkgs:
        let
          taskvoice = pkgs.rustPlatform.buildRustPackage {
            pname = cargoToml.package.name;
            version = cargoToml.package.version;
            src = self;

            cargoLock = {
              lockFile = ./Cargo.lock;
            };

            nativeBuildInputs = [
              pkgs.cmake
              pkgs.installShellFiles
              pkgs.makeWrapper
              pkgs.pkg-config
            ];

            buildInputs = pkgs.lib.optionals pkgs.stdenv.isLinux [
              pkgs.alsa-lib
            ];

            # Integration tests exercise Taskwarrior, Git, and local mock servers;
            # run `just check` or `CI=1 cargo test --locked` in `nix develop`.
            doCheck = false;

            # Completions and man pages come from the built binary, so they match its flags.
            postInstall = ''
              install -Dm644 config.example.toml "$out/share/taskvoice/config.example.toml"
            '' + pkgs.lib.optionalString (pkgs.stdenv.buildPlatform.canExecute pkgs.stdenv.hostPlatform) ''
              installShellCompletion --cmd taskvoice \
                --bash <("$out/bin/taskvoice" completions bash) \
                --zsh <("$out/bin/taskvoice" completions zsh) \
                --fish <("$out/bin/taskvoice" completions fish)
              "$out/bin/taskvoice" man --dir man
              installManPage man/*.1
            '' + ''
              wrapProgram "$out/bin/taskvoice" \
                --suffix PATH : "${pkgs.lib.makeBinPath [ pkgs.taskwarrior3 ]}"
            '';

            meta = with pkgs.lib; {
              description = cargoToml.package.description;
              homepage = cargoToml.package.repository;
              license = licenses.mit;
              mainProgram = "taskvoice";
              platforms = platforms.unix;
            };
          };
        in
        {
          inherit taskvoice;
          default = taskvoice;
        });

      apps = forAllSystems (system: pkgs: {
        default = {
          type = "app";
          program = pkgs.lib.getExe self.packages.${system}.taskvoice;
        };
      });

      devShells = forAllSystems (system: pkgs: {
        default = pkgs.mkShell {
          inputsFrom = [ self.packages.${system}.taskvoice ];
          packages = with pkgs; [
            cargo
            cargo-deny
            cargo-machete
            cargo-nextest
            clippy
            just
            lychee
            mdbook
            python3
            rustc
            rustfmt
            taskwarrior3
          ];
        };
      });
    };
}

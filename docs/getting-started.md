# Getting Started with Selfie

This guide will walk you through installing selfie, setting up your first configuration, and
creating your first packages.

## Installation

### Release Binaries

Each release has prebuilt binaries for macOS and Linux. This guide needs only the `selfie` archive;
the MCP server for AI assistants is a separate, optional download. The
[README](../README.md#release-binaries) shows how to download, verify and install either.

### From Source

Building selfie needs [Rust](https://rustup.rs) 1.95 or later and a C linker, such as the one in
Xcode's command line tools or Debian's `build-essential`. `selfie sync` needs git 2.25 or later.

```bash
git clone https://github.com/turboladen/selfie.git
cd selfie
cargo install --path crates/cli --locked
```

### Verify Installation

```bash
selfie --help
```

You should see the main help output with available commands.

## Initial Setup

### 1. Set Up Shell Completion (Optional)

Enable tab completion for selfie commands. Selfie supports two completion modes:

- **Dynamic completions** (recommended) — completes commands, flags, **and package names**
- **Static completions** — completes commands and flags only

#### Dynamic Completions (Recommended)

Dynamic completions call back into the selfie binary on each TAB press, so they can complete package
names from your configured `package_directory`, and the names of standalone dotfiles for the
`selfie dotfiles` commands that take one. They come from the configuration file every command reads,
in `SELFIE_CONFIG_DIR` when it is set; a `--package-directory` given on the same command line does
not reach completion. Add one of these lines to your shell config:

```bash
# Bash — add to ~/.bashrc (on macOS, ~/.bash_profile)
eval "$(COMPLETE=bash selfie)"

# Zsh — add to ~/.zshrc
source <(COMPLETE=zsh selfie)
```

```fish
# Fish — add to ~/.config/fish/config.fish
COMPLETE=fish selfie | source
```

After restarting your shell, `selfie package install <TAB>` will show available package names.

#### Static Completions (Fallback)

If you prefer pre-generated completion scripts (no binary callback), you can generate them with
`selfie completion <shell>`. These complete commands, subcommands, and flags but not package names.

##### Bash

```bash
selfie completion bash > ~/.selfie-completion.bash
echo 'source ~/.selfie-completion.bash' >> ~/.bashrc # on macOS, ~/.bash_profile
```

If you have the `bash-completion` package (version 2), you can instead save the script as
`~/.local/share/bash-completion/completions/selfie`, and it loads with no line in your shell config.

##### Zsh

```bash
mkdir -p ~/.zfunc
selfie completion zsh > ~/.zfunc/_selfie
echo 'fpath=(~/.zfunc $fpath); autoload -U compinit && compinit' >> ~/.zshrc
```

If a framework such as Oh My Zsh already runs `compinit`, add the `fpath=(~/.zfunc $fpath)` part
above the line that loads the framework instead.

##### Fish

```fish
mkdir -p ~/.config/fish/completions
selfie completion fish > ~/.config/fish/completions/selfie.fish
```

Fish loads the file the next time you complete a `selfie` command.

##### PowerShell

```powershell
selfie completion powershell > selfie.ps1
```

Then source `selfie.ps1` from your PowerShell profile.

`selfie completion elvish` prints a script for Elvish.

### 2. Create the Directories

Selfie reads its configuration from `~/.config/selfie/`. Your package files can live anywhere; this
guide keeps them in `~/.selfie/packages`:

```bash
mkdir -p ~/.config/selfie ~/.selfie/packages
```

### 3. Set Your Environment

Create your configuration file at `~/.config/selfie/config.yaml`:

```yaml
environment: macos # or linux, ubuntu, arch, etc.
package_directory: ~/.selfie/packages
```

Choose an environment name that makes sense for your current system and context. This can be:

- `macos`, `macos-work`, `macos-home` for macOS systems with different contexts
- `ubuntu`, `debian`, `arch`, `fedora` for specific Linux distributions
- `linux-dev`, `linux-ci` for Linux with context
- `github-actions`, `ci` for CI/CD environments
- Any custom name that describes your environment and context

### 4. Validate Your Configuration

```bash
selfie config validate
```

This checks your configuration file and prints the settings in effect, defaults included. It changes
nothing, and fails when there is no configuration file.

## Your First Package

Let's create a package for `ripgrep`, a popular text search tool.

### 1. Create the Package File

```bash
selfie spec create ripgrep --interactive
```

This will prompt you for package details and create a template file. Alternatively, create it
manually:

```bash
selfie spec create ripgrep
```

### 2. Edit the Package Definition

```bash
selfie spec edit ripgrep
```

This opens the package file in your default editor. Update it with your preferred installation
method:

```yaml
name: ripgrep
description: Fast text search tool that respects gitignore
homepage: https://github.com/BurntSushi/ripgrep

environments:
  macos:
    install: brew install ripgrep
    check: which rg

  ubuntu:
    install: sudo apt update && sudo apt install -y ripgrep
    check: which rg

  arch:
    install: sudo pacman -S ripgrep
    check: which rg

  ci:
    install: |
      curl -LO https://github.com/BurntSushi/ripgrep/releases/download/13.0.0/ripgrep_13.0.0_amd64.deb
      sudo dpkg -i ripgrep_13.0.0_amd64.deb
    check: which rg
```

### 3. Validate the Package

```bash
selfie spec validate ripgrep
```

This checks your package definition for syntax errors and validates the structure.

`selfie spec validate --all` checks every package spec, whatever environments it declares, and every
standalone dotfile spec. A package spec with no entry for the current environment draws the same
notice as `selfie spec validate <name>` gives it. It prints one table row per spec, with its status
(valid, warnings, errors, unparsable, ambiguous or unlistable) and its issues: a count at each
level, where an unparsable file failed, or how many files claim an ambiguous name. Then come the
issues of each spec that has a problem, then a summary line.

### 4. Install the Package

```bash
selfie package install ripgrep
```

Selfie will:

1. Check if the package is already installed
2. Install any dependencies if needed
3. Run the installation command for your current environment

## Essential Commands

### Package Management

```bash
# List all available packages
selfie spec list

# Search for packages by keyword (matches name and description)
selfie spec search node

# Get detailed information about a package
selfie spec info ripgrep

# Check if a package is installed
selfie package check ripgrep

# List every package with its installation status
selfie package list

# List only the packages that are not installed
selfie package list --not-installed

# Show what installing every missing package would do, then install them
selfie package install --all --dry-run
selfie package install --all

# Set up a new machine: install every missing package, then deploy the dotfiles of
# every installed one
selfie package install --all --deploy-dotfiles

# Create a new package
selfie spec create my-tool

# Edit an existing package
selfie spec edit my-tool

# Remove a package definition (asks first; --yes skips the question)
selfie spec remove my-tool
```

### Dotfiles

```bash
# Track a dotfile; selfie asks whether it belongs to a package or stands alone
selfie dotfiles track ~/.gitconfig

# Track a dotfile beside an existing package's spec
selfie dotfiles track ~/.config/ripgrep/config --package ripgrep

# Track a dotfile with no package to install, as a standalone spec
selfie dotfiles track ~/.config/fish/conf.d/aliases.fish --name aliases

# Deploy every dotfile for the current environment
selfie dotfiles deploy
```

A standalone spec goes in the dotfiles directory, `dotfiles` beside your package directory unless
[`dotfiles_directory`](configuration.md#dotfiles_directory) names another, and
`selfie dotfiles
track` needs that directory to exist.

### Configuration

```bash
# Validate your configuration
selfie config validate

# Use a different environment temporarily
selfie --environment=linux package install ripgrep

# Use a different package directory
selfie --package-directory=/path/to/packages package list
```

### Global Options

```bash
# Verbose output for debugging
selfie --verbose package install ripgrep

# Disable colored output
selfie --no-color package list

# Override environment setting
selfie --environment=ci package install ripgrep
```

## Package Repository Setup

For better organization and backup, consider setting up a git repository for your packages. Make it
the parent of the package directory, so the standalone dotfiles directory beside it is in the
repository too:

### 1. Create a Repository

```bash
mkdir -p ~/my-selfie/packages ~/my-selfie/dotfiles
cd ~/my-selfie
git init
```

### 2. Update Your Configuration

Edit `~/.config/selfie/config.yaml`:

```yaml
environment: macos
package_directory: ~/my-selfie/packages
```

### 3. Add Some Packages

Create a few essential packages for your workflow:

```bash
cd ~/my-selfie
selfie spec create node
selfie spec create docker
selfie spec create kubectl
```

### 4. Version Control

```bash
git add .
git commit -m "Initial package definitions"
git remote add origin https://github.com/your-username/my-selfie.git
git push -u origin HEAD
```

Now your packages are versioned and can be used across multiple machines or backed up safely. From
here on, [`selfie sync`](sync.md) can commit, push and pull them for you.

## Next Steps

- Check out [use case examples](use-cases/) for real-world scenarios
- Read the [package file reference](package-files.md) for advanced features
- Explore [configuration options](configuration.md) for customization
- Browse [example packages](examples/) for inspiration

## Troubleshooting

### Command Not Found

If `selfie` isn't found after installation:

1. Ensure the directory it was installed into is in your PATH: `~/.cargo/bin` for a build from
   source, or wherever you put the release binary
2. Try restarting your shell
3. Rebuild from source: `cargo install --path crates/cli --locked`

### Permission Errors

If you get permission errors during package installation:

1. Check that your installation commands are correct for your system
2. Some packages may require `sudo` - include it in your install commands
3. Verify your user has appropriate permissions

### Package Validation Fails

If package validation fails:

1. Check YAML syntax with `selfie spec validate package-name`
2. Ensure all required fields are present
3. Verify environment names match your configuration
4. Check that commands are appropriate for your system

### Need Help?

- Run any command with `--help` for detailed usage information
- Use `--verbose` flag for detailed debugging output
- Check the [configuration guide](configuration.md) for setup issues

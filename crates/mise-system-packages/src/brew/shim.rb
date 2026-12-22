# frozen_string_literal: true

# mise's Homebrew formula build shim.
#
# Evaluates a homebrew/core formula .rb file and runs its `install` method
# against mise's prefix layout, without Homebrew installed. This implements
# the commonly-used subset of the Formula DSL; formulae that reach outside it
# fail loudly with a clear message rather than miscompiling silently.
#
# Contract with the Rust side (src/system/packages/brew/source.rs), all via
# environment variables:
#   MISE_BREW_PREFIX        Homebrew prefix (/opt/homebrew, ...)
#   MISE_BREW_CELLAR        <prefix>/Cellar
#   MISE_BREW_REPOSITORY    Homebrew repository (== prefix on macOS,
#                           <prefix>/Homebrew on Linux); optional
#   MISE_BREW_FORMULA_FILE  path to the formula .rb (sha-verified by Rust)
#   MISE_BREW_NAME          canonical formula name
#   MISE_BREW_VERSION       upstream version ("2.12.3")
#   MISE_BREW_PKG_VERSION   keg directory name ("2.12.3_1")
#   MISE_BREW_BUILDPATH     staged source directory (also the cwd, except
#                           during `post_install`)
#   MISE_BREW_CACHE         download cache for resources/patches
#   MISE_BREW_MAKE_JOBS     build parallelism
#
# The main source archive is downloaded, verified, and staged by Rust before
# this script runs; the shim only downloads resources and external patches
# (each verified against the sha256 declared in the formula).

require "digest/sha2"
require "etc"
require "fileutils"
require "find"
# IO#wait_readable, which formulae use to time out a prompt
require "io/wait"
require "open-uri"
require "open3"
require "pathname"
require "rbconfig"
require "shellwords"
require "tmpdir"

# A tap that ships its own download strategy loads Homebrew's with
# `require "download_strategy"` and subclasses one of its classes. mise has
# already fetched the source archive (a private GitHub release asset, through
# the configured credentials), so these only let the formula load. Kept in
# step with tap_formula_metadata.rb.
module Kernel
  HOMEBREW_INTERNAL_LIBS = %w[
    download_strategy formula utils utils/github utils/curl utils/formatter
    language/java language/node language/perl language/php language/python
  ].freeze
  alias_method :mise_original_require, :require
  def require(name) = HOMEBREW_INTERNAL_LIBS.include?(name.to_s) ? true : mise_original_require(name)
end

class AbstractDownloadStrategy
  def initialize(*, **); end
  def method_missing(*) = nil
  def respond_to_missing?(*) = true

  class << self
    def method_missing(*) = nil
    def respond_to_missing?(*) = true
  end
end
class CurlDownloadStrategy < AbstractDownloadStrategy; end
class NoUnzipCurlDownloadStrategy < CurlDownloadStrategy; end
class CurlGitHubPackagesDownloadStrategy < CurlDownloadStrategy; end
# A tap may define these itself with its own superclass (`class X <
# CurlDownloadStrategy`), which a predefined class would reject as a superclass
# mismatch. They are created only when a formula refers to one that no file
# has defined.
class Object
  def self.const_missing(name)
    case name
    when :GitHubPrivateRepositoryDownloadStrategy
      const_set(name, Class.new(CurlDownloadStrategy))
    when :GitHubPrivateRepositoryReleaseDownloadStrategy
      const_set(name, Class.new(GitHubPrivateRepositoryDownloadStrategy))
    else
      super
    end
  end
end
class VCSDownloadStrategy < AbstractDownloadStrategy; end
class GitDownloadStrategy < VCSDownloadStrategy; end

MISE_BREW_PREFIX = Pathname.new(ENV.fetch("MISE_BREW_PREFIX"))
MISE_BREW_CELLAR = Pathname.new(ENV.fetch("MISE_BREW_CELLAR"))
MISE_BREW_FORMULA_FILE = Pathname.new(ENV.fetch("MISE_BREW_FORMULA_FILE"))
MISE_BREW_NAME = ENV.fetch("MISE_BREW_NAME")
MISE_BREW_VERSION = ENV.fetch("MISE_BREW_VERSION")
MISE_BREW_PKG_VERSION = ENV.fetch("MISE_BREW_PKG_VERSION")
MISE_BREW_BUILDPATH = Pathname.new(ENV.fetch("MISE_BREW_BUILDPATH"))
MISE_BREW_CACHE = Pathname.new(ENV.fetch("MISE_BREW_CACHE"))
MISE_BREW_MAKE_JOBS = ENV.fetch("MISE_BREW_MAKE_JOBS", "4")

# Homebrew defines these as globals, and tap formulae and their helpers read
# them directly (e.g. `HOMEBREW_PREFIX.to_s != "/usr/local"`).
HOMEBREW_PREFIX = MISE_BREW_PREFIX
HOMEBREW_CELLAR = MISE_BREW_CELLAR
HOMEBREW_REPOSITORY = Pathname.new(ENV.fetch("MISE_BREW_REPOSITORY", MISE_BREW_PREFIX.to_s))
HOMEBREW_LIBRARY = HOMEBREW_REPOSITORY + "Library"

def ohai(*args)
  $stdout.puts "==> #{args.join(" ")}"
  $stdout.flush
end

def opoo(message)
  $stderr.puts "Warning: #{message}"
end

def odie(message)
  $stderr.puts "Error: #{message}"
  exit 1
end

# The command readers from Homebrew's Utils that formulae call. As with
# `system`, an optional leading Hash sets environment variables.
module Utils
  def self.popen_read(*args)
    args = args.map { |arg| arg.is_a?(Hash) ? arg : arg.to_s }
    IO.popen(args, &:read)
  end

  def self.safe_popen_read(*args)
    output = popen_read(*args)
    raise "command failed: #{args.reject { |arg| arg.is_a?(Hash) }.join(" ")}" unless $?.success?
    output
  end
end

class ShimUnsupportedError < StandardError; end

def shim_unsupported!(feature)
  raise ShimUnsupportedError,
        "formula uses `#{feature}`, which mise's source-build shim does not support"
end

module MiseDownload
  module_function

  # download with redirects into the cache, verify, return the path
  def fetch(url, sha256, context)
    raise "#{context}: missing sha256" if sha256.to_s.strip.empty?
    sha256 = sha256.to_s.strip.downcase
    raise "#{context}: malformed sha256" unless sha256.match?(/\A[0-9a-f]{64}\z/)

    MISE_BREW_CACHE.mkpath
    dest = MISE_BREW_CACHE + "#{sha256}--#{File.basename(URI(url).path)}"
    unless dest.file? && Digest::SHA256.file(dest).hexdigest == sha256
      ohai "Downloading #{url}"
      tmp = Pathname.new("#{dest}.incomplete")
      URI.open(url, "rb", redirect: true) do |remote|
        tmp.open("wb") { |f| IO.copy_stream(remote, f) }
      end
      actual = Digest::SHA256.file(tmp).hexdigest
      if actual != sha256
        tmp.unlink
        raise "#{context}: sha256 mismatch (expected #{sha256}, got #{actual})"
      end
      tmp.rename(dest)
    end
    dest
  end

  # unpack an archive the way brew stages sources: if the archive contains a
  # single top-level directory, its contents become the stage root. A name
  # without a known extension (GitHub's codeload URLs, for one) falls back to
  # the content, as brew does
  def unpack(archive, dest)
    dest.mkpath
    case archive.basename.to_s
    when /\.(tar\.(gz|xz|bz2|zst)|tgz|txz|tbz2?|tar|crate)\z/i
      system_or_die "tar", "xf", archive.to_s, "-C", dest.to_s
    when /\.zip\z/i
      system_or_die "unzip", "-qo", archive.to_s, "-d", dest.to_s
    when /\.(gz|xz|bz2)\z/i
      data = `#{archive.to_s =~ /xz\z/ ? "xz -dc" : archive.to_s =~ /bz2\z/ ? "bzip2 -dc" : "gzip -dc"} #{Shellwords.escape(archive.to_s)}`
      raise "failed to decompress #{archive}" unless $?.success?
      (dest + archive.basename.to_s.sub(/\.(gz|xz|bz2)\z/i, "")).binwrite(data)
    else
      if File.binread(archive, 4) == "PK\x03\x04".b
        system_or_die "unzip", "-qo", archive.to_s, "-d", dest.to_s
      elsif tarball?(archive)
        system_or_die "tar", "xf", archive.to_s, "-C", dest.to_s
      else
        FileUtils.cp archive, dest
      end
    end
    entries = dest.children
    return entries.first if entries.size == 1 && entries.first.directory?
    dest
  end

  # tar sniffs the compression itself; an empty file lists as an empty archive
  def tarball?(archive)
    archive.size.positive? &&
      system("tar", "tf", archive.to_s, out: File::NULL, err: File::NULL)
  end

  def system_or_die(*args)
    raise "command failed: #{args.join(" ")}" unless system(*args)
  end
end

module OS
  def self.mac? = RbConfig::CONFIG["host_os"].include?("darwin")
  def self.linux? = RbConfig::CONFIG["host_os"].include?("linux")

  module Mac
    def self.version = MacOSVersion.release
  end

  module Linux
    def self.languages = ["en"]
  end
end

class MacOSVersion
  include Comparable
  SYMBOLS = {
    tahoe: "26", sequoia: "15", sonoma: "14", ventura: "13",
    monterey: "12", big_sur: "11", catalina: "10.15", mojave: "10.14",
    high_sierra: "10.13", sierra: "10.12", el_capitan: "10.11",
  }.freeze

  def self.host
    @host ||= begin
      version = OS.mac? ? `sw_vers -productVersion`.strip : "0"
      new(version.empty? ? "0" : version)
    end
  end

  # What `MacOS.version` reports. Like Homebrew, it drops the patch release:
  # "15" for 15.3.1, "10.15" for 10.15.7.
  def self.release
    @release ||= begin
      parts = host.to_s.split(".")
      new(parts.first(parts.first.to_i >= 11 ? 1 : 2).join("."))
    end
  end

  def self.from_symbol(sym) = new(SYMBOLS.fetch(sym.to_sym, "0"))

  def initialize(version) = @version = version.to_s

  def <=>(other)
    other = self.class.from_symbol(other) if other.is_a?(Symbol)
    other = self.class.new(other.to_s) unless other.is_a?(MacOSVersion)
    Gem::Version.new(@version) <=> Gem::Version.new(other.to_s)
  end

  def to_s = @version
  def major = @version.split(".").first.to_i
  def same_release?(other)
    other = self.class.from_symbol(other) if other.is_a?(Symbol)
    other = self.class.new(other.to_s) unless other.is_a?(MacOSVersion)
    mine = @version.split(".").map(&:to_i)
    theirs = other.to_s.split(".").map(&:to_i)
    mine[0] == theirs[0] && (mine[0] >= 11 || mine[1] == theirs[1])
  end
  def requires_nehalem_cpu? = false
end

module Hardware
  module CPU
    def self.arch = RbConfig::CONFIG["host_cpu"] =~ /arm|aarch64/ ? :arm64 : :x86_64
    def self.arm? = arch == :arm64
    def self.intel? = arch == :x86_64
    def self.is_64_bit? = true
    def self.cores = Etc.respond_to?(:nprocessors) ? Etc.nprocessors : 4
  end
end

module MacOS
  def self.version = MacOSVersion.release

  def self.sdk_path
    @sdk_path ||= Pathname.new(`xcrun --show-sdk-path 2>/dev/null`.strip)
  end

  def self.sdk_path_if_needed = OS.mac? ? sdk_path : nil

  module CLT
    def self.installed? = OS.mac? && File.directory?("/Library/Developer/CommandLineTools")
  end

  module Xcode
    def self.installed? = false
  end
end

class Version
  include Comparable

  def initialize(version) = @version = version.to_s

  def <=>(other) = Gem::Version.new(comparable(@version)) <=> Gem::Version.new(comparable(other))
  def to_s = @version
  def to_str = @version
  def inspect = @version.inspect

  def major = token(0)
  def minor = token(1)
  def patch = token(2)
  def major_minor = Version.new(parts[0, 2].to_a.map { |t| t.match?(/\A[0-9]+\z/) ? t.to_i.to_s : t }.join("."))
  def major_minor_patch = Version.new(parts[0, 3].to_a.map { |t| t.match?(/\A[0-9]+\z/) ? t.to_i.to_s : t }.join("."))
  def csv = @version.split(",").map { |part| Version.new(part) }

  private

  # Hyphen-joined numbers such as a date (2024-01-31) compare by component.
  def comparable(version) = version.to_s.tr("-", ".").gsub(/[^0-9.].*\z/, "").sub(/\.\z/, "")

  # A hyphen-joined numeric version (2024-01-31) has its components split on
  # the hyphens, any other version on its dots.
  def separator = @version.match?(/\A[0-9]+(?:-[0-9]+)+\z/) ? "-" : "."

  def parts = @version.split(separator)

  def token(idx)
    part = parts[idx]
    part.nil? ? nil : Version.new(part)
  end
end

# A String that names a literal path, which a wrapper script must not expand.
class MiseLiteralPath < String; end

# Escapes `text` for use between double quotes in bash.
def mise_bash_escape(text) = text.to_s.gsub(/[\\"$`]/) { |char| "\\#{char}" }

# Pathname extensions mirroring brew's
class Pathname
  def install(*sources)
    mkpath
    sources.flatten.each do |src|
      case src
      when Hash
        src.each { |from, to| install_one(from, self + to) }
      else
        install_one(src, self + Pathname.new(src.to_s).basename)
      end
    end
  end

  def install_one(src, dest)
    src = Pathname.new(src.to_s)
    raise "cannot install #{src}: does not exist" unless src.exist? || src.symlink?
    dest.dirname.mkpath
    FileUtils.mv src.to_s, dest.to_s
    # So the rest of `install` can run what it put in its own bin or sbin, whatever
    # mode a download left it with. Owner write stays so a later inreplace or
    # write still works. MiseCleaner sets the final mode.
    keg = MISE_BREW_CELLAR + MISE_BREW_NAME + MISE_BREW_PKG_VERSION
    exec_dirs = [keg + "bin", keg + "sbin"].map { |dir| dir.cleanpath.to_s }
    dest.chmod(0o755) if dest.file? && !dest.symlink? && exec_dirs.include?(dest.dirname.cleanpath.to_s)
  end
  private :install_one

  # Like Homebrew, a relative source is resolved against this directory, so
  # `bin.install_symlink "foo" => "bar"` links bin/bar to bin/foo.
  def install_symlink(*sources)
    mkpath
    sources.flatten.each do |src|
      case src
      when Hash
        src.each { |from, to| make_relative_symlink(Pathname.new(from.to_s).expand_path(self), self + to) }
      else
        src = Pathname.new(src.to_s).expand_path(self)
        make_relative_symlink(src, self + src.basename)
      end
    end
  end

  def make_relative_symlink(target, link)
    # Checked before anything is unlinked: `bin.install_symlink "tool"` with an
    # existing bin/tool would otherwise replace the file with a link to itself.
    # The parents are also compared physically, so `"alias/tool" => "tool"` with
    # bin/alias pointing at bin is caught too; the leaf is not resolved, since
    # replacing an existing link that already points at the target is fine.
    same_entry_through_aliased_parent =
      target.basename == link.basename &&
      target.dirname.exist? && link.dirname.exist? &&
      target.dirname.realpath == link.dirname.realpath
    if target.expand_path == link.expand_path || same_entry_through_aliased_parent
      raise "cannot symlink #{link} to itself"
    end

    link.dirname.mkpath
    link.unlink if link.symlink? || link.file?
    link.make_symlink(target.relative_path_from(link.dirname))
  end
  private :make_relative_symlink

  def install_metafiles(from = Pathname.pwd)
    mkpath
    Pathname.new(from).children.each do |child|
      next unless child.file?
      next unless child.basename.to_s =~ /\A(readme|license|licence|copying|copyright|news|changelog|changes|authors)(\.|\z)/i
      FileUtils.cp child, self
    end
  end

  def atomic_write(content)
    dirname.mkpath
    File.write(to_s, content)
  end

  def append_lines(content)
    open("a") { |f| f.puts(content) }
  end

  def ensure_executable!
    chmod(0o755) if file?
  end

  # ---- wrapper scripts ----
  # Homebrew's script writers. Each makes its script executable, and keeps it
  # writable so a later `inreplace` works.

  # `bin.write_exec_script libexec/"tool"` writes bin/tool, which runs the target.
  def write_exec_script(*targets)
    targets.flatten!
    if targets.empty?
      opoo "no exec scripts to write to #{self}: the list of targets is empty"
      return
    end
    targets.each do |target|
      name = Pathname.new(target.to_s).basename
      (self + name).write_bash_script(%(exec "#{bash_value(target)}" "$@"))
    end
  end

  # `(bin/"tool").write_env_script libexec/"tool", KEY: "value"`, optionally with
  # arguments for the target before the variables.
  def write_env_script(target, args_or_env, env = nil)
    args, env = env.nil? ? [nil, args_or_env] : [args_or_env, env]
    raise ArgumentError, "#{env.inspect} is not a Hash" unless env.is_a?(Hash)

    exports = env.map { |key, value| "#{key}=\"#{bash_value(value)}\" " }.join
    write_bash_script(%(#{exports}exec "#{bash_value(target)}" #{Array(args).join(" ")} "$@"))
  end

  # Moves every file here to `dst` and leaves an env script in its place.
  def env_script_all_files(dst, env)
    dst.mkpath
    return unless directory?

    # Homebrew globs `*`, which skips dotfiles. Listing instead keeps a `[` or
    # `*` in the path from being read as a pattern.
    files = children.reject { |file| file.directory? || file.basename.to_s.start_with?(".") }
    files.sort.each do |file|
      moved = dst + file.basename
      raise Errno::EEXIST, moved.to_s if moved.exist?

      dst.install(file)
      file.write_env_script(moved, env)
    end
  end

  def write_jar_script(target_jar, script_name, java_opts = "", java_version: nil)
    # a launcher with no default JDK would only fail once it is run
    home = Language::Java.java_home(java_version)
    if home.nil?
      wanted = " matches Java #{java_version}" if java_version
      raise "write_jar_script: no installed openjdk#{wanted}; the formula must depend on one"
    end
    java_home = Language::Java.overridable_java_home_env(java_version, home)[:JAVA_HOME]
    (self + script_name.to_s).write_bash_script(
      %(export JAVA_HOME="#{java_home}"\n) +
        %(exec "${JAVA_HOME}/bin/java" #{java_opts} -jar "#{bash_value(target_jar)}" "$@"),
    )
  end

  def write_bash_script(body)
    write("#!/bin/bash\n#{body}\n")
    chmod(0o755)
  end
  protected :write_bash_script

  # For use between double quotes. A literal path is escaped, so a `$` in the
  # prefix does not expand; any other String is written as the formula wrote it.
  def bash_value(value)
    case value
    when Pathname, MiseLiteralPath then mise_bash_escape(value)
    else value.to_s
    end
  end
  private :bash_value
end

# brew's Pathname#write creates missing parent directories. It has to be
# prepended: redefining `write` inside `class Pathname` replaces the core
# method, leaving `super` nothing to call.
module MisePathnameWrite
  def write(...)
    dirname.mkpath
    super
  end
end
Pathname.prepend(MisePathnameWrite)

# The permission pass of brew's Cleaner (Library/Homebrew/cleaner.rb and
# extend/os/*/cleaner.rb) over bin and sbin: scripts and native executables
# become executable, whatever created them, and other files lose the bit. brew
# uses 0555 and 0444; owner write stays here.
module MiseCleaner
  # thin Mach-O magic => the unpack format for its header fields
  MACH_O_FORMATS = {
    "\xFE\xED\xFA\xCE".b => "N", "\xFE\xED\xFA\xCF".b => "N",
    "\xCE\xFA\xED\xFE".b => "V", "\xCF\xFA\xED\xFE".b => "V",
  }.freeze
  # universal magic => [bytes per slice entry, unpack format of its file offset]
  FAT_LAYOUTS = { "\xCA\xFE\xBA\xBE".b => [20, "N"], "\xCA\xFE\xBA\xBF".b => [32, "Q>"] }.freeze

  def self.clean(formula)
    [formula.bin, formula.sbin].each do |dir|
      next unless dir.directory?
      dir.find do |path|
        Find.prune if formula.class.skip_clean_paths.include?(path.relative_path_from(formula.prefix).to_s)
        next if path.symlink? || !path.file?
        # reading the header needs a bit the file may not have; its mode is replaced anyway
        path.chmod(0o644) unless path.readable?
        path.chmod(executable?(path) ? 0o755 : 0o644)
      end
    end
  end

  def self.executable?(path)
    path.open("rb") do |file|
      head = file.read(1024).to_s
      next true if /\A#!\s*\S+/.match?(head)
      OS.mac? ? mach_o_executable?(file, head) : elf?(head)
    end
  end

  # an ELF file for System V or Linux
  def self.elf?(head) = head.start_with?("\x7FELF".b) && [0, 3].include?(head.getbyte(7))

  # MH_EXECUTE, in a thin binary or in any slice of a universal one
  def self.mach_o_executable?(file, head)
    offsets = [0]
    entry_size, format = FAT_LAYOUTS[head.byteslice(0, 4)]
    if entry_size
      count = head.byteslice(4, 4).to_s.unpack1("N")
      # Java class files share the magic, with their version (45 or more) here
      return false if count.nil? || count > 30
      offsets = (0...count).filter_map { |i| head.byteslice(16 + i * entry_size, 8).to_s.unpack1(format) }
    end
    offsets.any? do |offset|
      # a corrupt header can point anywhere, further than `seek` accepts
      next false if offset >= file.size
      file.seek(offset)
      header = file.read(16).to_s
      order = MACH_O_FORMATS[header.byteslice(0, 4)]
      order && header.byteslice(12, 4).to_s.unpack1(order) == 2
    end
  end
  private_class_method :executable?, :elf?, :mach_o_executable?
end

class BuildOptions
  # the options the config asks for, without their leading dashes
  SELECTED = ENV.fetch("MISE_BREW_OPTIONS", "").split.freeze

  # `depends_on "x" => :recommended` is used unless `without-x` is selected
  def self.recommended = (@recommended ||= [])
  # the names the formula gives `option`; `without-x` means x is on by default
  def self.declared = (@declared ||= [])

  def with?(name)
    name = name.respond_to?(:option_name) ? name.option_name : name.to_s
    return true if include?("with-#{name}")
    return false if self.class.declared.include?("with-#{name}")
    default_on = self.class.recommended.include?(name) ||
      self.class.declared.include?("without-#{name}")
    default_on && !include?("without-#{name}")
  end

  def without?(name) = !with?(name)
  def head? = false
  def stable? = true
  def bottle? = false
  def include?(name) = SELECTED.include?(name.to_s)
  def used_options = SELECTED.map { |name| "--#{name}" }
  def unused_options = []
end

# brew's build-environment helpers, grafted onto the real ENV object the way
# brew's EnvActivation does — formulae call `ENV.append`, `ENV.cc`, etc. and
# constant lookup always resolves `ENV` to Object::ENV, so the global must
# carry the methods itself
module BrewEnvExtension
  KNOWN_NOOPS = %i[
    permit_arch_flags runtime_cpu_detection O0 O1 O2 O3 Os
    cxx11 libcxx no_fixup_chains deverbose_build refurbish_args
    permit_weak_imports
  ].freeze

  def append(keys, value, separator = " ")
    Array(keys).each do |key|
      old = self[key.to_s]
      self[key.to_s] = old.nil? || old.empty? ? value.to_s : "#{old}#{separator}#{value}"
    end
  end

  def prepend(keys, value, separator = " ")
    Array(keys).each do |key|
      old = self[key.to_s]
      self[key.to_s] = old.nil? || old.empty? ? value.to_s : "#{value}#{separator}#{old}"
    end
  end

  def append_path(key, path) = append(key, path, File::PATH_SEPARATOR)
  def prepend_path(key, path) = prepend(key, path, File::PATH_SEPARATOR)

  def prepend_create_path(key, path)
    Pathname.new(path.to_s).mkpath
    prepend_path(key, path)
  end

  def remove(keys, value)
    Array(keys).each do |key|
      next if self[key.to_s].nil?
      self[key.to_s] = self[key.to_s].sub(value, "").strip
    end
  end

  def append_to_cflags(flag) = append(%w[CFLAGS CXXFLAGS], flag)
  def remove_from_cflags(flag) = remove(%w[CFLAGS CXXFLAGS], flag)

  def cc = fetch("CC", "cc")
  def cxx = fetch("CXX", "c++")
  def cflags = self["CFLAGS"]
  def cxxflags = self["CXXFLAGS"]
  def cppflags = self["CPPFLAGS"]
  def ldflags = self["LDFLAGS"]

  def make_jobs = MISE_BREW_MAKE_JOBS.to_i

  def deparallelize
    old = delete("MAKEFLAGS")
    if block_given?
      begin
        yield
      ensure
        self["MAKEFLAGS"] = old unless old.nil?
      end
    end
    old
  end

  def method_missing(name, *_args)
    unless KNOWN_NOOPS.include?(name)
      opoo "ENV.#{name} is not supported by mise's build shim (ignored)"
    end
    nil
  end

  def respond_to_missing?(_name, _include_private = false) = true
end

ENV.extend(BrewEnvExtension)

class Resource
  attr_reader :name
  attr_accessor :owner

  def initialize(name)
    @name = name
    @specs = {}
  end

  def url(url = nil, **specs)
    @url = url unless url.nil?
    @specs.merge!(specs)
    @url
  end

  def sha256(sha = nil)
    @sha256 = sha unless sha.nil?
    @sha256
  end

  def version(version = nil)
    @version = version unless version.nil?
    @version || (@url && Version.new(@url[/[0-9]+(?:\.[0-9]+)+/].to_s))
  end

  def mirror(url) = (@mirrors ||= []) << url
  def using = @specs[:using]
  def livecheck(&) = nil

  def patch(*, &)
    # building against an unpatched resource silently produces a wrong
    # artifact — refuse instead
    shim_unsupported!("resource patches")
  end

  # the verified download itself, for a formula that copies the file rather
  # than staging it. Like Homebrew's, its name carries a checksum prefix.
  def cached_download
    shim_unsupported!("resource with download strategy #{using.inspect}") unless using.nil?
    raise "resource #{name}: missing url" if @url.nil?
    MiseDownload.fetch(@url, @sha256, "resource #{name}")
  end

  # unpack into `target` (or a tmpdir) and run the optional block there
  def stage(target = nil, &block)
    shim_unsupported!("resource with download strategy #{using.inspect}") unless using.nil?
    raise "resource #{name}: missing url" if @url.nil?
    archive = MiseDownload.fetch(@url, @sha256, "resource #{name}")
    if target
      target = Pathname.new(target.to_s)
      stage_dir = Pathname.new(Dir.mktmpdir("mise-resource-"))
      root = MiseDownload.unpack(archive, stage_dir)
      target.mkpath
      FileUtils.cp_r("#{root}/.", target.to_s)
      FileUtils.remove_entry(stage_dir)
      block&.call(self)
    else
      raise "resource #{name}: stage requires a target or a block" unless block
      Dir.mktmpdir("mise-resource-") do |dir|
        root = MiseDownload.unpack(archive, Pathname.new(dir))
        Dir.chdir(root) { block.call(self) }
      end
    end
  end
end

class PatchSpec
  def initialize(strip, formula_file)
    @strip = strip
    @formula_file = formula_file
  end

  def url(url = nil, **)
    @url = url unless url.nil?
    @url
  end

  def sha256(sha = nil)
    @sha256 = sha unless sha.nil?
    @sha256
  end

  def data!
    @data = true
  end

  def apply!
    if @data
      content = @formula_file.read.split(/^__END__$/, 2)[1]
      raise "formula declares a DATA patch but has no __END__ section" if content.nil?
      apply_content(content.sub(/\A\n/, ""))
    elsif @url
      file = MiseDownload.fetch(@url, @sha256, "patch")
      apply_content(file.read)
    end
  end

  private

  def apply_content(content)
    ohai "Applying patch (-p#{@strip})"
    Open3.popen2e("patch", "-g", "0", "-f", "-p#{@strip}") do |stdin, out, thread|
      stdin.write(content)
      stdin.close
      output = out.read
      raise "patch failed:\n#{output}" unless thread.value.success?
      $stdout.puts output
    end
  end
end

# reference to an installed dependency, as returned by Formula["name"]
class DependencyFormula
  def initialize(name) = @name = name

  def opt_prefix = MISE_BREW_PREFIX + "opt" + @name
  def opt_bin = opt_prefix + "bin"
  def opt_lib = opt_prefix + "lib"
  def opt_include = opt_prefix + "include"
  def opt_libexec = opt_prefix + "libexec"
  def opt_share = opt_prefix + "share"
  def opt_frameworks = opt_prefix + "Frameworks"

  # resolved keg path (through the opt symlink)
  def prefix = opt_prefix.exist? ? opt_prefix.realpath : opt_prefix
  def bin = prefix + "bin"
  def lib = prefix + "lib"
  def include = prefix + "include"
  def libexec = prefix + "libexec"
  def share = prefix + "share"

  def installed? = opt_prefix.exist?
  def any_installed? = installed?

  def version
    Version.new(prefix.basename.to_s.sub(/_\d+\z/, ""))
  rescue StandardError
    Version.new("0")
  end

  def name = @name
  def to_s = @name
end

# Homebrew's Language::* mixins (Library/Homebrew/language/*.rb). A formula
# pulls one in from its class body, e.g. `include Language::Python::Virtualenv`
# in qmk. That is a CONSTANT reference, so neither method_missing fallback
# covers it: an undefined one raises NameError while the class body is still
# being evaluated, before the build can report what it does not support.
#
# The mixins only contribute install-time helpers, so empty modules are the right
# shape: calling one still fails loudly and specifically through
# Formula#method_missing. tap.rs keeps this block identical to the metadata
# shim's; Python::Virtualenv is filled in right after it.
module Language
  module Java; end
  module Node
    module Shebang; end
  end
  module Perl
    module Shebang; end
  end
  module PHP
    module Shebang; end
  end
  module Python
    module Shebang; end
    module Virtualenv; end
  end
end

module Language
  module Python
    # The subset of Library/Homebrew/language/python.rb that
    # `virtualenv_install_with_resources` needs. Like Homebrew, each resource is
    # staged and installed on its own, in declaration order, with `--no-deps`
    # and `--no-binary :all:`, so every runtime package is a resource whose
    # sha256 the formula declares. Like Homebrew, pip builds in an isolated
    # environment by default, so a build backend such as setuptools or hatchling
    # is fetched by pip itself; `build_isolation: false` uses only what the venv
    # already has, with no index access.
    module Virtualenv
      class Virtualenv
        attr_reader :root

        def initialize(formula, root, python)
          @formula = formula
          @root = Pathname.new(root.to_s)
          @python = python.to_s
        end

        def create(system_site_packages: true, without_pip: true)
          args = ["-m", "venv"]
          args << "--system-site-packages" if system_site_packages
          args << "--without-pip" if without_pip
          @formula.system @python, *args, @root.to_s
        end

        def pip_install(targets, build_isolation: true)
          Array(targets).flatten.each do |target|
            if target.is_a?(Resource) && target.url.to_s.end_with?(".whl")
              # a pure-Python wheel is installed as the file itself, under its
              # own name (pip validates it); staging would unzip it
              wheel = MiseDownload.fetch(target.url, target.sha256, "resource #{target.name}")
              Dir.mktmpdir("mise-wheel-") do |dir|
                named = Pathname.new(dir) + File.basename(URI(target.url).path)
                FileUtils.cp wheel, named
                do_install(named, build_isolation)
              end
            elsif target.is_a?(Resource)
              target.stage { do_install(Pathname.pwd, build_isolation) }
            else
              do_install(target, build_isolation)
            end
          end
        end

        # install and expose the console scripts it created in the keg's bin
        def pip_install_and_link(targets, **options)
          before = bin_entries
          pip_install(targets, **options)
          created = bin_entries - before
          @formula.bin.install_symlink(created) unless created.empty?
        end

        private

        def bin_entries = Dir[(@root + "bin" + "*").to_s].map { |path| Pathname.new(path) }

        # The venv has no pip of its own (`--without-pip`); the interpreter it
        # was created from installs into it, as Homebrew does.
        def do_install(target, build_isolation)
          venv_python = (@root + "bin/python").to_s
          args = ["-v", "--no-deps", "--no-binary=:all:", "--ignore-installed",
                  "--disable-pip-version-check"]
          args += ["--no-build-isolation", "--no-index"] unless build_isolation
          @formula.system @python, "-m", "pip", "--python=#{venv_python}", "install", *args, target.to_s
        end
      end

      def virtualenv_create(venv_root, python = "python", formula = self, system_site_packages: true, without_pip: true)
        venv = Virtualenv.new(formula, venv_root, shim_python_for(python))
        venv.create(system_site_packages: system_site_packages, without_pip: without_pip)
        venv
      end

      def virtualenv_install_with_resources(system_site_packages: true, without: nil, start_with: nil, end_with: nil, using: nil)
        python = using || shim_default_python
        venv = virtualenv_create(libexec, python, system_site_packages: system_site_packages)

        excluded = Array(without).map(&:to_s)
        first = Array(start_with).map(&:to_s)
        last = Array(end_with).map(&:to_s)
        pending = resources.reject { |r| excluded.include?(r.name) }
        by_name = pending.to_h { |r| [r.name, r] }
        # start_with/end_with are ordered lists: honor the order given, not the
        # declaration order
        head = first.filter_map { |n| by_name[n] }
        tail = last.filter_map { |n| by_name[n] }
        ordered = head + (pending - head - tail) + tail
        venv.pip_install ordered
        venv.pip_install_and_link buildpath
        venv
      end

      private

      # `python@3.12` -> the dependency's opt keg, else whatever is on PATH
      def shim_python_for(python)
        python = python.to_s
        declared = self.class.declared_dependency_names
        key = python.delete("@")
        dep = declared.find { |name| name == python || name.delete("@") == key }
        if dep
          path = MISE_BREW_PREFIX + "opt" + dep + "bin" + dep.delete("@")
          return path.to_s if path.executable?
        end
        found = which(python) || which(key) || which("python3")
        raise "no #{python} interpreter found; the formula must depend on one" if found.nil?
        found.to_s
      end

      def shim_default_python
        self.class.declared_dependency_names.find { |name| name.match?(/\Apython@3\.\d+\z/) } || "python3"
      end
    end
  end
end

module Language
  # From Library/Homebrew/language/node.rb. The `std_npm_*` argument helpers are
  # not provided, so a call to one names it in the error.
  module Node
    # Homebrew puts its own npm ahead of one the user installed globally, and
    # always takes `node`'s. A formula that depends only on a `node@N` gets that
    # one's here, so an unrelated `node` in the prefix cannot take over.
    def self.setup_npm_environment
      return if @env_set

      @env_set = true
      formula = Formula.instance_variable_get(:@formula_subclass)
      declared = (formula&.declared_dependency_names || [])
        .map { |name| name.split("/").last }
        .grep(/\Anode(@\d+)?\z/)
      node = declared.include?("node") ? "node" : declared.first || "node"
      ENV.prepend_path "PATH", DependencyFormula.new(node).opt_libexec + "bin"
    end

    def self.method_missing(name, *) = shim_unsupported!("Language::Node.#{name}")
  end
end

module Language
  # The JAVA_HOME helpers from Library/Homebrew/language/java.rb, which formulae
  # pass to `write_env_script` and which `write_jar_script` uses.
  module Java
    # The opt libexec of an installed openjdk. `version` is a major ("21") or a
    # minimum ("21+"). One the formula depends on at run time comes first, since
    # the receipt records it and prune keeps it; then, as in Homebrew, the
    # unversioned one and the newest `openjdk@N`.
    def self.java_home(version = nil)
      can_be_newer = version.to_s.end_with?("+")
      wanted = version.to_i
      versioned = Dir.children((MISE_BREW_PREFIX + "opt").to_s)
        .grep(/\Aopenjdk@\d+\z/)
        .sort_by { |name| -name.split("@").last.to_i }
      formula = Formula.instance_variable_get(:@formula_subclass)
      declared = (formula&.runtime_dependency_names || [])
        .map { |name| name.split("/").last }
        .grep(/\Aopenjdk(@\d+)?\z/)
      openjdk = (declared + ["openjdk", *versioned]).uniq.map { |name| DependencyFormula.new(name) }.find do |dep|
        next false unless dep.installed?
        next true if wanted.zero?
        major = dep.version.major.to_s.to_i
        major == wanted || (can_be_newer && major > wanted)
      end
      return if openjdk.nil?
      OS.mac? ? openjdk.opt_libexec + "openjdk.jdk/Contents/Home" : openjdk.opt_libexec
    rescue Errno::ENOENT
      nil
    end

    def self.java_home_env(version = nil) = { JAVA_HOME: MiseLiteralPath.new(java_home(version).to_s) }

    def self.overridable_java_home_env(version = nil, home = java_home(version))
      # Inside `"${JAVA_HOME:-...}"` a `}` ends the expansion and a `'` opens a
      # quote, and macOS's bash 3.2 keeps the backslash of `\}`, so print both.
      home = mise_bash_escape(home)
        .gsub(/[}']/) { |char| format("$(printf \\\\%03o)", char.ord) }
      { JAVA_HOME: "${JAVA_HOME:-#{home}}" }
    end
  end
end

# Homebrew's Requirement base class (Library/Homebrew/requirement.rb). A tap
# formula can subclass it to declare a custom platform check, then name the
# subclass in `depends_on`. The subclass body only uses the class-level DSL
# (`fatal`, `satisfy`, `default_formula`, ...), and `satisfy` blocks reference
# Homebrew internals such as `MacOS`, so they are never evaluated here.
class Requirement
  class << self
    def method_missing(*) = nil
    def respond_to_missing?(*) = true
  end
end

# Homebrew vendors ruby-macho as `MachO` (Library/Homebrew/vendor), and a tap
# formula's `post_install` can use it to rewrite install names. Like the
# `Language` mixins it is a constant reference, so it must exist for the
# formula to even reach the call. mise does not vendor ruby-macho, and it does
# not relocate source-built kegs either, so a `post_install` that edits dylibs
# is normally undoing Homebrew's own relocation. While `post_install` runs,
# each call warns and returns an inert value (no dylibs, no change) so the rest
# of the method still runs; anywhere else, such as `install`, it fails the
# build.
$shim_in_post_install = false

def shim_macho_call!(feature, result = nil)
  shim_unsupported!(feature) unless $shim_in_post_install
  opoo "skipping #{feature}: mise's source-build shim has no Mach-O support"
  result
end

class MachOFileStub
  LIST_READERS = %i[linked_dylibs rpaths dylib_id_and_rpaths].freeze

  def method_missing(name, *)
    shim_macho_call!("MachO file #{name}", LIST_READERS.include?(name) ? [] : nil)
  end

  def respond_to_missing?(*) = true
end

module MachO
  class << self
    def open(*) = shim_macho_call!("MachO.open", MachOFileStub.new)
    def method_missing(name, *) = shim_macho_call!("MachO.#{name}")
    def respond_to_missing?(*) = true
  end

  module Tools
    class << self
      def dylibs(*) = shim_macho_call!("MachO::Tools.dylibs", [])
      def method_missing(name, *) = shim_macho_call!("MachO::Tools.#{name}")
      def respond_to_missing?(*) = true
    end
  end
end

class Formula
  include FileUtils

  class << self
    def inherited(subclass)
      super
      Formula.instance_variable_set(:@formula_subclass, subclass)
    end

    def [](name) = DependencyFormula.new(name.to_s)

    # ---- recorded-but-inert metadata DSL ----
    def desc(*); end
    def homepage(*); end
    def license(*); end
    def revision(*); end
    def version_scheme(*); end
    def compatibility_version(*); end
    def no_autobump!(*, **); end
    def mirror(*); end

    def url(url = nil, **)
      @url = url
    end

    def sha256(*args)
      # top-level stable sha; bottle-block shas never reach here because the
      # bottle block is not evaluated
    end

    def version(v = nil)
      @explicit_version = v unless v.nil?
    end

    # blocks that must not be evaluated
    def bottle(&) = nil
    def head(*, &) = nil
    def livecheck(&) = nil
    def service(&) = nil
    def test(&) = nil
    def plist_options(*); end

    def stable(&block)
      class_exec(&block) if block
    end

    # only the names are kept: the build needs to know which python the formula
    # asked for. Dependencies themselves are poured by the Rust side.
    def depends_on(*args)
      spec = args.first
      name = spec.is_a?(Hash) ? spec.keys.first : spec
      return unless name.is_a?(String)
      tags = spec.is_a?(Hash) ? Array(spec.values.first) : []
      short = name.split("/").last
      BuildOptions.recommended << short if tags.include?(:recommended)
      # an optional or recommended one counts only if this build selects it
      unselected = !(tags & [:optional, :recommended]).empty? && !BuildOptions.new.with?(short)
      declared_dependency_names << name unless unselected
      runtime_dependency_names << name if (tags & [:build, :test]).empty? && !unselected
    end

    def declared_dependency_names = (@declared_dependency_names ||= [])
    def runtime_dependency_names = (@runtime_dependency_names ||= [])
    # older formulae pass the bounds as a trailing positional hash
    def uses_from_macos(spec = nil, _bounds = nil, **options)
      depends_on(spec || options.select { |key, _| key.is_a?(String) }) if OS.linux?
    end
    def keg_only(*); end
    def skip_clean(*paths) = skip_clean_paths.concat(paths.flatten)
    def skip_clean_paths = (@skip_clean_paths ||= [])
    def link_overwrite(*); end
    def conflicts_with(*, **); end
    def fails_with(*, &) = nil
    def needs(*); end
    def env(*); end
    def build = BuildOptions.new
    def option(name, *) = BuildOptions.declared << name.to_s
    def deprecated_option(*); end
    def pour_bottle?(*, &) = nil
    def allow_network_access!(*); end
    def deny_network_access!(*); end

    def deprecate!(**kwargs)
      opoo "formula is deprecated upstream#{kwargs[:because] ? " (#{kwargs[:because]})" : ""}"
    end

    def disable!(**kwargs)
      opoo "formula is disabled upstream#{kwargs[:because] ? " (#{kwargs[:because]})" : ""}"
    end

    # ---- platform-conditional blocks ----
    def on_macos(&block)
      class_exec(&block) if OS.mac? && block
    end

    def on_linux(&block)
      class_exec(&block) if OS.linux? && block
    end

    def on_arm(&block)
      class_exec(&block) if Hardware::CPU.arm? && block
    end

    def on_intel(&block)
      class_exec(&block) if Hardware::CPU.intel? && block
    end

    # `on_system :linux, macos: :ventura_or_older` — run on linux, or on
    # macOS when the host version matches the comparator
    def on_system(*conditions, macos: nil, &block)
      run = conditions.include?(:linux) && OS.linux?
      run ||= OS.mac? && macos && macos_condition_matches?(macos)
      class_exec(&block) if run && block
    end

    def macos_condition_matches?(condition)
      sym = condition.to_s
      base, comparator = if sym.end_with?("_or_older")
        [sym.delete_suffix("_or_older"), :or_older]
      elsif sym.end_with?("_or_newer")
        [sym.delete_suffix("_or_newer"), :or_newer]
      else
        [sym, :==]
      end
      unless MacOSVersion::SYMBOLS.key?(base.to_sym)
        # an unknown version symbol must not silently skip install logic
        shim_unsupported!("on_system macos condition #{condition.inspect}")
      end
      host = MacOSVersion.host
      target = MacOSVersion.from_symbol(base.to_sym)
      case comparator
      when :or_older then host <= target || host.same_release?(target)
      when :or_newer then host >= target
      else host.same_release?(target)
      end
    end
    private :macos_condition_matches?

    # macOS-version blocks (on_sonoma, on_ventura :or_older, ...)
    MacOSVersion::SYMBOLS.each_key do |sym|
      define_method(:"on_#{sym}") do |comparator = :==, &block|
        next unless OS.mac? && block
        host = MacOSVersion.host
        target = MacOSVersion.from_symbol(sym)
        run = case comparator
              when :or_older then host <= target || host.same_release?(target)
              when :or_newer then host >= target
              else host.same_release?(target)
              end
        class_exec(&block) if run
      end
    end

    # ---- resources & patches ----
    def resource(name, &block)
      @resources ||= {}
      res = Resource.new(name)
      res.instance_eval(&block) if block
      @resources[name] = res
    end

    def resources = (@resources ||= {})

    def patch(strip = :p1, src = nil, &block)
      @patches ||= []
      strip, src = :p1, strip if strip == :DATA || strip.is_a?(String)
      spec = PatchSpec.new(strip.to_s.delete_prefix("p"), MISE_BREW_FORMULA_FILE)
      if src == :DATA
        spec.data!
      elsif src.is_a?(String)
        # inline patch string is unsupported; brew core doesn't use it
        shim_unsupported!("inline patch strings")
      end
      spec.instance_eval(&block) if block
      @patches << spec
    end

    def patches = (@patches ||= [])

    # Unknown class-level DSL is almost always newly-added inert metadata
    # (livecheck variants, autobump markers, ...) — formula files track
    # brew's current DSL, so failing here would break working formulae every
    # time brew adds an annotation. Warn so it stays visible. Install-time
    # helpers (instance methods) still fail loudly: those shape the build.
    def method_missing(name, *_args, &_block)
      opoo "ignoring unknown formula DSL `#{name}` (mise build shim)"
      nil
    end

    def respond_to_missing?(_name, _include_private = false) = true
  end

  # ---- instance API used inside def install ----
  def name = MISE_BREW_NAME
  def version = Version.new(MISE_BREW_VERSION)
  def pkg_version = MISE_BREW_PKG_VERSION
  def build = BuildOptions.new
  def head? = false
  def stable? = true

  # Whether an earlier version of this formula is installed. The keg being
  # built already exists by now, and only a finished install has a receipt.
  def any_version_installed?
    rack = MISE_BREW_CELLAR + name
    rack.directory? && rack.children.any? do |keg|
      keg.basename.to_s != MISE_BREW_PKG_VERSION && (keg + "INSTALL_RECEIPT.json").file?
    end
  end

  def prefix = MISE_BREW_CELLAR + name + MISE_BREW_PKG_VERSION
  def opt_prefix = MISE_BREW_PREFIX + "opt" + name
  def opt_bin = opt_prefix + "bin"
  def opt_lib = opt_prefix + "lib"
  def opt_libexec = opt_prefix + "libexec"
  def opt_share = opt_prefix + "share"

  def bin = prefix + "bin"
  def sbin = prefix + "sbin"
  def lib = prefix + "lib"
  def libexec = prefix + "libexec"
  def include = prefix + "include"
  def frameworks = prefix + "Frameworks"
  def share = prefix + "share"
  def pkgshare = share + name
  def elisp = share + "emacs/site-lisp" + name
  def man = share + "man"
  (1..8).each { |n| define_method(:"man#{n}") { man + "man#{n}" } }
  def doc = share + "doc" + name
  def info = share + "info"
  def bash_completion = prefix + "etc/bash_completion.d"
  def zsh_completion = share + "zsh/site-functions"
  def fish_completion = share + "fish/vendor_completions.d"
  def pkgetc = etc + name

  # etc/var live in the prefix, outside the keg (survive upgrades)
  def etc = MISE_BREW_PREFIX + "etc"
  def var = MISE_BREW_PREFIX + "var"

  def buildpath = MISE_BREW_BUILDPATH
  def testpath = shim_unsupported!("testpath")

  def deps = []
  def declared_deps = []

  def resource(name)
    res = self.class.resources.fetch(name) { raise "undefined resource #{name.inspect}" }
    res.owner = self
    res
  end

  def resources = self.class.resources.values.each { |r| r.owner = self }

  # ---- build helpers ----
  def system(cmd, *args)
    args = args.map(&:to_s)
    pretty = ([cmd] + args).join(" ")
    ohai pretty
    # single-string invocations go through the shell, like Kernel#system
    ok = Kernel.system(cmd.to_s, *args)
    raise "command failed: #{pretty}" unless ok
  end

  def quiet_system(cmd, *args)
    Kernel.system(cmd.to_s, *args.map(&:to_s), out: File::NULL, err: File::NULL)
  end

  def which(cmd)
    ENV.fetch("PATH", "").split(File::PATH_SEPARATOR).each do |dir|
      candidate = Pathname.new(dir) + cmd.to_s
      return candidate if candidate.executable? && candidate.file?
    end
    nil
  end

  def inreplace(paths, before = nil, after = nil, audit_result = true, &block)
    Array(paths).each do |path|
      path = Pathname.new(path.to_s)
      content = path.read
      replaced = content.dup
      if block
        ext = InreplaceText.new(replaced)
        block.call(ext)
        replaced = ext.text
      else
        raise "inreplace: missing before/after" if before.nil?
        case before
        when Regexp then replaced.gsub!(before, after.to_s)
        else replaced = replaced.gsub(before.to_s, after.to_s)
        end
      end
      if audit_result && replaced == content
        raise "inreplace in #{path} made no substitutions — the formula may need updating"
      end
      path.write(replaced)
    end
  end

  def cd(path, &block) = Dir.chdir(path.to_s, &block)

  def mkdir(name, &block)
    path = Pathname.new(name.to_s)
    path.mkpath
    block ? Dir.chdir(path.to_s, &block) : path
  end

  def with_env(env)
    values = env.to_h { |key, value| [key.to_s, value.nil? ? nil : value.to_s] }
    previous = values.to_h { |key, _value| [key, ENV[key]] }
    begin
      ENV.update(values)
      yield
    ensure
      ENV.update(previous)
    end
  end

  def loader_path = OS.mac? ? "@loader_path" : "$ORIGIN"

  def rpath(source: bin, target: lib)
    "#{loader_path}/#{Pathname.new(target.to_s).relative_path_from(Pathname.new(source.to_s))}"
  end

  def std_configure_args
    [
      "--disable-debug",
      "--disable-dependency-tracking",
      "--disable-silent-rules",
      "--prefix=#{prefix}",
      "--libdir=#{lib}",
    ]
  end

  def std_cmake_args(install_prefix: prefix, install_libdir: "lib", find_framework: "LAST")
    [
      "-DCMAKE_INSTALL_PREFIX=#{install_prefix}",
      "-DCMAKE_INSTALL_LIBDIR=#{install_libdir}",
      "-DCMAKE_BUILD_TYPE=Release",
      "-DCMAKE_FIND_FRAMEWORK=#{find_framework}",
      "-DCMAKE_VERBOSE_MAKEFILE=ON",
      "-DBUILD_TESTING=OFF",
      "-Wno-dev",
    ]
  end

  def std_meson_args
    ["--prefix=#{prefix}", "--libdir=#{lib}", "--buildtype=release", "--wrap-mode=nofallback"]
  end

  def std_cargo_args(root: prefix, path: ".")
    ["--jobs", ENV["MAKEFLAGS"].to_s[/-j(\d+)/, 1] || MISE_BREW_MAKE_JOBS, "--locked", "--root", root.to_s, "--path", path.to_s].tap(&:compact!)
  end

  def std_go_args(ldflags: nil, output: bin/name, tags: nil)
    args = ["-trimpath", "-o=#{output}"]
    args += ["-tags=#{Array(tags).join(",")}"] if tags
    args += ["-ldflags=#{Array(ldflags).join(" ")}"] if ldflags
    args
  end

  def generate_completions_from_executable(*commands, base_name: name, shells: [:bash, :zsh, :fish], shell_parameter_format: nil)
    shells.each do |shell|
      completion_dir = { bash: bash_completion, zsh: zsh_completion, fish: fish_completion }.fetch(shell)
      file_name = { bash: base_name, zsh: "_#{base_name}", fish: "#{base_name}.fish" }.fetch(shell)
      shell_arg = case shell_parameter_format
                  when nil then shell.to_s
                  when :flag then "--#{shell}"
                  when :arg then "--shell=#{shell}"
                  when :none then nil
                  when :click then nil # click uses env vars; handled below
                  when String then "#{shell_parameter_format}#{shell}"
                  end
      cmd = commands.map(&:to_s)
      cmd << shell_arg unless shell_arg.nil?
      env = {}
      if shell_parameter_format == :click
        env["_#{base_name.upcase.tr("-", "_")}_COMPLETE"] = "#{shell}_source"
      end
      output, status = Open3.capture2(env, *cmd)
      raise "completion generation failed: #{cmd.join(" ")}" unless status.success?
      completion_dir.mkpath
      (completion_dir + file_name).write(output)
    end
  end

  def time = Time.now

  def post_install; end

  # unknown instance helpers: fail loudly
  def method_missing(name, *args, &block)
    shim_unsupported!("#{name} (install-time helper)")
  end

  def respond_to_missing?(_name, _include_private = false) = true

  class InreplaceText
    attr_reader :text

    def initialize(text) = @text = text

    def gsub!(before, after, audit_result = true)
      result = @text.gsub!(before, after.to_s)
      raise "inreplace: #{before.inspect} not found" if result.nil? && audit_result
      result
    end

    def sub!(before, after)
      @text.sub!(before, after.to_s)
    end

    def change_make_var!(flag, new_value)
      replaced = @text.gsub!(/^#{Regexp.escape(flag)}[ \t]*[\\?\\+\\:]?=[ \t]*((?:.*\\\n)*.*)$/, "#{flag}=#{new_value}")
      opoo "change_make_var! #{flag} did nothing" if replaced.nil?
      replaced
    end
  end
end

# A Homebrew Pathname extension this shim lacks raises NoMethodError; name it as
# unsupported, like a missing Formula helper.
def shim_missing_pathname_method(error)
  return unless error.is_a?(NoMethodError) && error.receiver.is_a?(Pathname)
  return if error.receiver.respond_to?(error.name, true)
  "Pathname##{error.name}"
rescue ArgumentError # raised without a receiver
  nil
end

def main
  load MISE_BREW_FORMULA_FILE.to_s
  klass = Formula.instance_variable_get(:@formula_subclass)
  odie "no Formula subclass found in #{MISE_BREW_FORMULA_FILE}" if klass.nil?
  formula = klass.new

  Dir.chdir(MISE_BREW_BUILDPATH.to_s)
  klass.patches.each(&:apply!)

  ohai "#{MISE_BREW_NAME}: running install"
  formula.prefix.mkpath
  formula.install
  MiseCleaner.clean(formula)
  # `brew` runs `post_install` later, away from the staged source. Staying in
  # the build tree would let it shadow the keg: `python -c "import pkg"` would
  # load the uncompiled ./pkg rather than the installed one.
  Dir.mktmpdir("mise-postinstall-") do |dir|
    Dir.chdir(dir) do
      $shim_in_post_install = true
      formula.post_install
      $shim_in_post_install = false
    end
  end

  if formula.prefix.children.empty?
    odie "install completed but the keg at #{formula.prefix} is empty"
  end
rescue ShimUnsupportedError => e
  odie e.message
rescue StandardError => e
  $stderr.puts e.backtrace.first(10).map { |l| "  #{l}" }.join("\n") if ENV["MISE_DEBUG"]
  missing = shim_missing_pathname_method(e)
  begin
    shim_unsupported!(missing) if missing
  rescue ShimUnsupportedError => unsupported
    odie unsupported.message
  end
  odie "build failed: #{e.message}"
end

main

# frozen_string_literal: true

# Extract the subset of Homebrew Formula metadata mise needs to build a
# third-party formula from source. This does not load or invoke Homebrew.

module JSON
  def self.generate(value)
    case value
    when Hash
      "{#{value.map { |key, item| "#{generate(key.to_s)}:#{generate(item)}" }.join(",")}}"
    when Array
      "[#{value.map { |item| generate(item) }.join(",")}]"
    when String
      '"' + value.each_codepoint.map { |codepoint|
        case codepoint
        when 0x08 then "\\b"
        when 0x09 then "\\t"
        when 0x0a then "\\n"
        when 0x0c then "\\f"
        when 0x0d then "\\r"
        when 0x22 then '\\"'
        when 0x5c then "\\\\"
        when 0...0x20 then format("\\u%04x", codepoint)
        else codepoint.chr("UTF-8")
        end
      }.join + '"'
    when Numeric then value.to_s
    when true then "true"
    when false then "false"
    when nil then "null"
    else raise TypeError, "cannot encode #{value.class} as JSON"
    end
  end
end

FORMULA_FILE = ENV.fetch("MISE_BREW_SOURCE_PATH")
FORMULA_NAME = ENV.fetch("MISE_BREW_NAME")

module OS
  def self.mac? = ENV.fetch("MISE_BREW_OS") == "macos"
  def self.linux? = ENV.fetch("MISE_BREW_OS") == "linux"
end

class MacOSVersion
  include Comparable

  SYMBOLS = {
    tahoe: "26", sequoia: "15", sonoma: "14", ventura: "13",
    monterey: "12", big_sur: "11", catalina: "10.15", mojave: "10.14",
    high_sierra: "10.13", sierra: "10.12", el_capitan: "10.11"
  }.freeze

  def self.host
    @host ||= new(ENV.fetch("MISE_BREW_MACOS_VERSION"))
  end

  # What `MacOS.version` reports. Like Homebrew, it drops the patch release:
  # "15" for 15.3.1, "10.15" for 10.15.7.
  def self.release
    @release ||= begin
      parts = host.to_s.split(".")
      new(parts.first(parts.first.to_i >= 11 ? 1 : 2).join("."))
    end
  end

  def self.from_symbol(symbol) = new(SYMBOLS.fetch(symbol.to_sym))
  def initialize(version) = (@version = version.to_s)

  def <=>(other)
    other = self.class.from_symbol(other) if other.is_a?(Symbol)
    other = self.class.new(other.to_s) unless other.is_a?(MacOSVersion)
    version_parts <=> other.version_parts
  end

  # Trailing zeros do not count, so 15 and 15.0 are equal, as they are in the
  # source build shim.
  def version_parts
    parts = @version.split(".").map(&:to_i)
    parts.pop while parts.size > 1 && parts.last.zero?
    parts
  end

  def same_release?(other)
    other = self.class.from_symbol(other) if other.is_a?(Symbol)
    other = self.class.new(other.to_s) unless other.is_a?(MacOSVersion)
    mine = @version.split(".").map(&:to_i)
    theirs = other.to_s.split(".").map(&:to_i)
    mine[0] == theirs[0] && (mine[0] >= 11 || mine[1] == theirs[1])
  end

  def to_s = @version
end

# A class body may ask for the macOS release, often inside `on_macos`:
# `skip_clean "libexec" if MacOS.version >= "27"`.
module OS
  module Mac
    def self.version = MacOSVersion.release
  end
end
MacOS = OS::Mac

module Hardware
  module CPU
    def self.arm? = RUBY_PLATFORM.match?(/arm|aarch64/)
    def self.intel? = !arm?
    def self.arch = arm? ? :arm64 : :x86_64
  end
end

class Array
  def second = self[1]
  def third = self[2]
  def fourth = self[3]
  def fifth = self[4]
end

class MetadataVersion
  def initialize(value) = @value = value.to_s
  def to_s = @value
  def to_str = @value
  def csv = @value.split(",").map { |part| self.class.new(part) }
  def before_comma = self.class.new(@value.split(",", 2).first)
  def dots_to_underscores = @value.tr(".", "_")
  def major = self.class.new(@value.split(".")[0])
  def minor = self.class.new(@value.split(".")[1])
  def patch = self.class.new(@value.split(".")[2])
  def major_minor = self.class.new(@value.split(".")[0, 2].join("."))
  def major_minor_patch = self.class.new(@value.split(".")[0, 3].join("."))
end

# Homebrew's Language::* mixins (Library/Homebrew/language/*.rb). A formula
# pulls one in from its class body, e.g. `include Language::Python::Virtualenv`
# in qmk. That is a CONSTANT reference, so the method_missing DSL fallback does
# not cover it: an undefined one raises NameError while the class body is still
# being evaluated, before any metadata has been read.
#
# The mixins only contribute install-time helpers, and this shim reads only what
# the class body declares, so empty modules are the right shape here.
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

# A tap that ships its own download strategy loads Homebrew's with
# `require "download_strategy"` and subclasses one of its classes. None of it
# runs here: mise only records which class a URL names, and downloads a GitHub
# release asset itself, authenticated with the configured GitHub credentials.
module Kernel
  HOMEBREW_INTERNAL_LIBS = %w[download_strategy formula utils utils/github utils/curl utils/formatter].freeze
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

# The name a `using:` option records. Symbols such as `:nounzip` are ordinary
# Homebrew options, so only a class, which carries behavior mise cannot run,
# is recorded.
def download_strategy_name(using) = using.is_a?(Class) ? using.name : nil

# Git URL forms recognized by Homebrew's DownloadStrategyDetector.
GIT_SOURCE_URL = %r{
  \A(?:
    https?://.+\.git\z |
    https?://(?:git\.sr\.ht|tangled\.sh)/[^/]+/[^/]+\z |
    git:// |
    ssh://git
  )
}x

# What a formula's `bottle do ... end` block declares: where the bottles are
# hosted, the rebuild number, and one checksum per platform tag. Anything else
# in the block (`cellar` aside) carries no metadata mise needs.
class BottleSpec
  attr_reader :root_url_value, :root_url_options, :rebuild_value, :cellar_value, :entries, :using_value

  def initialize
    @rebuild_value = 0
    @entries = {}
  end

  # `using:` names a download strategy, recorded separately; any other option
  # (`headers:`, ...) changes how the bottle is fetched.
  def root_url(value = nil, positional_options = nil, using: nil, **options)
    return if value.nil?

    if positional_options.is_a?(Hash)
      options = positional_options.merge(options)
      using ||= options.delete(:using)
    end

    @root_url_value = value.to_s
    # A symbol such as `:nounzip` is not a strategy mise can run, so it counts
    # as an unsupported option and the bottle builds from source.
    options = options.merge(using: using) unless using.nil? || using.is_a?(Class)
    @root_url_options = options
    @using_value = download_strategy_name(using)
  end
  def rebuild(value = nil) = (@rebuild_value = value.to_i unless value.nil?)
  def cellar(value = nil) = (@cellar_value = value unless value.nil?)

  # `sha256 cellar: :any, arm64_sonoma: "<hex>"`, or the older
  # `sha256 "<hex>" => :sonoma`
  def sha256(spec = nil, **options)
    spec = options if spec.nil?
    # No `cellar:` pins the bottle to the platform's default Cellar, which the
    # empty string stands for.
    cellar = spec[:cellar] || @cellar_value || ""
    cellar = ":#{cellar}" if cellar.is_a?(Symbol)
    spec.each do |key, value|
      next if key == :cellar
      tag, digest = value.is_a?(String) ? [key, value] : [value, key]
      @entries[tag.to_s] = { "cellar" => cellar.to_s, "sha256" => digest }
    end
  end
  def method_missing(*) = nil
  def respond_to_missing?(*) = true
end

# What `build` answers in a formula's class body (`depends_on "x" if
# build.with?("y")`). The metadata is the same whatever options a config
# selects, so it describes the formula as built with none: an option is off
# unless the formula declares `without-<name>`, which `recommended` dependencies
# do as well.
class MetadataBuildOptions
  def initialize(klass) = @klass = klass

  def with?(name)
    name = name.respond_to?(:option_name) ? name.option_name : name.to_s
    return false if @klass.declared_options.include?("with-#{name}")
    @klass.declared_options.include?("without-#{name}")
  end

  def without?(name) = !with?(name)
  def head? = false
  def stable? = true
  def bottle? = false
  def include?(_name) = false
  def used_options = []
  def unused_options = []
end

class Formula
  class << self
    def build = (@build ||= MetadataBuildOptions.new(self))

    attr_reader :source_url, :source_using, :source_tag, :source_sha256, :explicit_version, :revision_value,
                :runtime_dependencies, :build_dependencies, :keg_only_value,
                :keg_only_reason_value

    def declared_options = (@declared_options ||= [])
    def option(name, *) = declared_options << name.to_s

    def unsupported_requirements = (@unsupported_requirements ||= [])
    attr_reader :bottle_spec

    def inherited(subclass)
      Formula.instance_variable_set(:@subclass, subclass)
      subclass.instance_variable_set(:@runtime_dependencies, [])
      subclass.instance_variable_set(:@build_dependencies, [])
      subclass.instance_variable_set(:@revision_value, 0)
      subclass.instance_variable_set(:@keg_only_value, false)
      subclass.instance_variable_set(:@keg_only_reason_value, nil)
    end

    def url(value = nil, using: nil, tag: nil, **)
      return if value.nil?

      @source_url = value
      if using == :git || using == GitDownloadStrategy || (using.nil? && GIT_SOURCE_URL.match?(value.to_s))
        @source_using = ":git"
        @source_tag = tag
      else
        @source_using = download_strategy_name(using)
        @source_tag = nil
      end
    end
    def mirror(*) = nil
    def sha256(value = nil, **) = (@source_sha256 = value if value.is_a?(String))
    def version(value = nil)
      @explicit_version = MetadataVersion.new(value) unless value.nil?
      @explicit_version
    end
    def revision(value = nil) = (@revision_value = value.to_i unless value.nil?)
    def keg_only(reason = nil, *)
      @keg_only_value = true
      @keg_only_reason_value = reason
    end

    def depends_on(spec = nil, **options)
      spec = options if spec.nil? && options.keys.any? { |key| key.is_a?(String) }
      name, kind = spec.is_a?(Hash) ? spec.first : [spec, nil]
      return if name.nil?
      # A Requirement subclass (`depends_on MyRequirement`) is a platform check,
      # not a formula. Its `satisfy` block needs Homebrew internals, so it is not
      # enforced here; say so rather than silently treating the host as compatible.
      if name.is_a?(Class)
        Formula.unsupported_requirements << name.to_s
        return
      end
      # A Symbol names a Homebrew REQUIREMENT, not an installable formula:
      # `depends_on :macos`, `depends_on :linux`, `depends_on :xcode`, `depends_on :arm`.
      # Recording one as a dependency makes the resolver look up a formula called
      # "macos", which does not exist, and the 404 aborts the whole packages run.
      # (`depends_on macos: :tahoe` already falls out at the `name.nil?` guard above,
      # because its lone key is a Symbol rather than a String.)
      return if name.is_a?(Symbol)
      kinds = Array(kind)
      # Homebrew gives each of these an option of its own
      short_name = name.to_s.split("/").last
      declared_options << "with-#{short_name}" if kinds.include?(:optional)
      declared_options << "without-#{short_name}" if kinds.include?(:recommended)
      return if kind == :test || (!kinds.empty? && kinds.all? { |value| value == :test })
      target = kind == :build || kinds.include?(:build) ? @build_dependencies : @runtime_dependencies
      target << name.to_s
    end

    # older formulae pass the bounds as a trailing positional hash
    def uses_from_macos(spec = nil, _bounds = nil, **options)
      return unless OS.linux?
      # A positional spec is recorded as it always was. The keyword form
      # (`uses_from_macos "zlib" => :optional`) was dropped before; its optional
      # ones stay off, since the metadata cannot know the selected options, but
      # still declare their option.
      return depends_on(spec) unless spec.nil?
      keyword_spec = options.select { |key, _| key.is_a?(String) }
      if Array(keyword_spec.values.first).include?(:optional)
        declared_options << "with-#{keyword_spec.keys.first.split("/").last}"
        return
      end
      depends_on(keyword_spec)
    end

    def stable(&block)
      class_exec(&block) if block
    end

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
    def on_system(*systems, macos: nil, &block)
      run = systems.include?(:linux) && OS.linux?
      run ||= OS.mac? && macos && macos_condition_matches?(macos)
      class_exec(&block) if run && block
    end

    def macos_condition_matches?(condition)
      value = condition.to_s
      base, comparison = if value.end_with?("_or_older")
        [value.delete_suffix("_or_older"), :or_older]
      elsif value.end_with?("_or_newer")
        [value.delete_suffix("_or_newer"), :or_newer]
      else
        [value, :==]
      end
      target = MacOSVersion.from_symbol(base)
      host = MacOSVersion.host
      case comparison
      when :or_older then host <= target || host.same_release?(target)
      when :or_newer then host >= target
      else host.same_release?(target)
      end
    end
    private :macos_condition_matches?

    MacOSVersion::SYMBOLS.each_key do |release|
      define_method(:"on_#{release}") do |comparison = nil, &block|
        next unless OS.mac? && block
        host = MacOSVersion.host
        target = MacOSVersion.from_symbol(release)
        matches = case comparison
                  when :or_older then host <= target || host.same_release?(target)
                  when :or_newer then host >= target
                  else host.same_release?(target)
                  end
        class_exec(&block) if matches
      end
    end

    def resource(*) = nil
    def patch(*) = nil
    # `pour_bottle? only_if: ...` restricts when a bottle may be used; mise does
    # not evaluate it, so such a formula stays on the source path.
    def pour_bottle?(*, **) = (@pour_bottle_restricted = true)
    def pour_bottle_restricted? = @pour_bottle_restricted || false

    def bottle(*, &block)
      return unless block
      @bottle_spec ||= BottleSpec.new
      begin
        @bottle_spec.instance_exec(&block)
      rescue StandardError, ScriptError
        # A block that uses Homebrew-only constants or receivers (`GitHub::...`,
        # `tap.user`) cannot be evaluated. Declare no bottle, so the formula
        # still loads and builds from source.
        @bottle_spec = nil
      end
    end
    def head(*) = nil
    def livecheck(*) = nil
    def service(*) = nil
    def test(*) = nil
    def method_missing(*) = nil
    def respond_to_missing?(*) = true
  end
end

# Match the formulae.brew.sh JSON: symbol reasons serialize as ":name",
# string reasons as-is.
def keg_only_reason_metadata(klass)
  reason = klass.keg_only_reason_value
  return nil if reason.nil?
  { "reason" => reason.is_a?(Symbol) ? reason.inspect : reason.to_s }
end

NUMERIC_WITH_DOTS = /[0-9]+(?:\.[0-9]+)+/.source

# e.g. https://github.com/foo/bar/releases/download/v1.2/foo-1.2.0.tar.gz
GITHUB_RELEASE_URL = %r{github\.com/.+/releases/download/(?:[rvV]_?)?(#{NUMERIC_WITH_DOTS})/}

# The tag path segment of a GitHub release URL. Homebrew tries this before any
# filename pattern (Library/Homebrew/version.rb, VERSION_PARSERS), and the order
# matters: release assets are routinely named for their platform rather than
# their version, so the path is both the only source when the filename carries
# no version at all (goku-arm.zip) and the more accurate one when it carries a
# partial version followed by a platform suffix (foo-1.2-darwin-arm64.tar.gz,
# where the filename pattern below over-captures "1.2-darwin-arm64").
def version_from_url_path(url)
  match = url.to_s.match(GITHUB_RELEASE_URL)
  match && match[1]
end

# The version carried by the archive's own filename, e.g. wget-1.21.4.tar.gz.
def version_from_basename(url)
  basename = File.basename(url.to_s).sub(/\.(tar\.(gz|xz|bz2|zst)|tgz|txz|zip|gz)\z/i, "")
  match = basename.match(/(?:^|[-_v])([0-9]+(?:\.[0-9A-Za-z]+)+(?:[-_.][0-9A-Za-z]+)*)/)
  # Homebrew's stem parsers accept a version with no dots when it ends the
  # name, e.g. LUFA-210130 or lame-398.
  # Hyphen-joined numbers, such as a date or 398-1, are one version.
  match ||= basename.match(/(?:\A|[-_])v?([0-9]{4}-[0-9]{2}-[0-9]{2})\z/)
  match ||= basename.match(/(?:\A|[-_])v?([0-9]+(?:-[0-9]+)+)\z/)
  match ||= basename.match(/(?:\A|[-_])v?([0-9]+)\z/)
  match && match[1]
end

# Homebrew tries its URL parsers in a fixed order and takes the first that
# matches; these are the two that cover the formulae mise builds from taps.
def inferred_version(url)
  version_from_url_path(url) || version_from_basename(url)
end

# A formula that reads files from its tap is evaluated under its absolute path
# in a tap checkout, so `require_relative` resolves next to it.
eval(STDIN.read.force_encoding("UTF-8"), TOPLEVEL_BINDING, ENV.fetch("MISE_BREW_SOURCE_FILE", FORMULA_FILE), 1)
klass = Formula.instance_variable_get(:@subclass)
raise "no Formula subclass found" unless klass
raise "formula has no stable URL" if klass.source_url.to_s.empty?
# A Git source has no archive checksum. Rust checks whether it can pour a
# bottle on this host and rejects Git sources on the build path.
raise "formula has no stable sha256" if klass.source_using != ":git" && klass.source_sha256.to_s.empty?
version = (klass.explicit_version || inferred_version(klass.source_tag || klass.source_url)).to_s
raise "could not infer formula version; add an explicit version declaration" if version.to_s.empty?

# Homebrew's bottle URL rules (Library/Homebrew/bottle.rb): a ghcr.io root is
# an OCI registry addressed by blob digest, anything else serves one tarball per
# tag named name-version.tag.bottle[.rebuild].tar.gz.
def bottle_metadata(klass, version)
  spec = klass.bottle_spec
  return {} if spec.nil? || spec.entries.empty?
  # A pour runs no Ruby, so a formula with a `post_install` hook stays on the
  # source path, where the shim runs it, rather than appear installed without it.
  return {} if klass.method_defined?(:post_install)
  # Likewise for a bottle restriction, declared as `pour_bottle? only_if:` or
  # as an overriding `pour_bottle?` method.
  return {} if klass.pour_bottle_restricted? || klass.method_defined?(:pour_bottle?)

  pkg_version = klass.revision_value.to_i > 0 ? "#{version}_#{klass.revision_value}" : version
  # Homebrew resolves an omitted root through `bottle_domain`, which mise does
  # not model, so a rootless declaration stays on the source path.
  return {} if spec.root_url_value.to_s.empty?
  # Options such as `headers:` change how the bottle is fetched, and mise's
  # downloader cannot send them, so the formula builds from source.
  return {} unless spec.root_url_options.to_h.empty?

  root = spec.root_url_value
  root = root.chomp("/")
  rebuild = spec.rebuild_value > 0 ? "#{spec.rebuild_value}." : ""
  files = spec.entries.to_h do |tag, entry|
    url = if root.start_with?("https://ghcr.io/v2/")
      image = FORMULA_NAME.tr("@", "/").tr("+", "x")
      # Homebrew names the registry repository acme/tools for a root of
      # ghcr.io/v2/acme/homebrew-tools.
      registry = root.sub(%r{\Ahttps://ghcr\.io/v2/([^/]+)/homebrew-}, 'https://ghcr.io/v2/\1/')
      "#{registry}/#{image}/blobs/sha256:#{entry["sha256"]}"
    else
      "#{root}/#{FORMULA_NAME}-#{pkg_version}.#{tag}.bottle.#{rebuild}tar.gz"
    end
    entry = entry.merge("url" => url)
    entry["using"] = spec.using_value if spec.using_value
    [tag, entry]
  end
  { "stable" => { "files" => files } }
end

metadata = {
  "name" => FORMULA_NAME,
  "tap" => ENV.fetch("MISE_BREW_TAP"),
  "versions" => { "stable" => version },
  "revision" => klass.revision_value || 0,
  "keg_only" => klass.keg_only_value || false,
  "keg_only_reason" => keg_only_reason_metadata(klass),
  "dependencies" => klass.runtime_dependencies || [],
  "build_dependencies" => klass.build_dependencies || [],
  "bottle" => bottle_metadata(klass, version),
  "from_tap_source" => true,
  "urls" => { "stable" => { "url" => klass.source_url, "checksum" => klass.source_sha256, "using" => klass.source_using }.compact },
  "ruby_source_path" => ENV.fetch("MISE_BREW_SOURCE_PATH"),
  "ruby_source_checksum" => { "sha256" => ENV.fetch("MISE_BREW_SOURCE_CHECKSUM") },
  "tap_git_head" => ENV.fetch("MISE_BREW_TAP_COMMIT"),
  "unsupported_requirements" => Formula.unsupported_requirements,
  "options" => klass.declared_options
}
puts JSON.generate(metadata)

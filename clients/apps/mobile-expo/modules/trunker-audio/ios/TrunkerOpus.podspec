# libopus (BSD-3-Clause), from its release and checked against its published
# SHA-256, as Android's CMakeLists.txt: Hermes has no WebAssembly, so the web
# client's decoder cannot run. `pod install` fetches it into opus/, which is
# not checked in. Built as CMake would for plain C with floating point.

require 'digest'
require 'fileutils'

OPUS_VERSION = '1.6.1'
OPUS_SHA256 = '6ffcb593207be92584df15b32466ed64bbec99109f007c82205f0194572411a1'

opus = File.join(__dir__, 'opus')
fetched = File.join(opus, OPUS_SHA256)
unless File.exist?(fetched)
  FileUtils.rm_rf(opus)
  FileUtils.mkdir_p(opus)
  archive = File.join(opus, 'opus.tar.gz')
  url = "https://downloads.xiph.org/releases/opus/opus-#{OPUS_VERSION}.tar.gz"
  system('curl', '-fsSL', '--retry', '3', '-o', archive, url) || raise("libopus could not be fetched from #{url}")
  found = Digest::SHA256.file(archive).hexdigest
  raise "libopus: expected SHA-256 #{OPUS_SHA256}, got #{found}" unless found == OPUS_SHA256
  system('tar', 'xzf', archive, '-C', opus, '--strip-components', '1') || raise('libopus could not be unpacked')
  FileUtils.rm(archive)
  FileUtils.touch(fetched)
end

# The lists libopus's own builds use: "NAME = \", then a file a line.
listed = lambda do |file, name|
  list = File.read(File.join(opus, file))[/^#{name} = \\\n((?:.*\\\n)*.*)/, 1] || raise("libopus: #{file} has no #{name}")
  list.scan(/\S+\.c\b/).map { |source| "opus/#{source}" }
end
sources = listed.call('opus_sources.mk', 'OPUS_SOURCES') + listed.call('opus_sources.mk', 'OPUS_SOURCES_FLOAT') +
          listed.call('celt_sources.mk', 'CELT_SOURCES') +
          listed.call('silk_sources.mk', 'SILK_SOURCES') + listed.call('silk_sources.mk', 'SILK_SOURCES_FLOAT')

Pod::Spec.new do |s|
  s.name = 'TrunkerOpus'
  s.version = OPUS_VERSION
  s.summary = 'libopus, decoding only'
  s.homepage = 'https://opus-codec.org'
  s.license = 'BSD-3-Clause'
  s.author = 'Xiph.Org'
  s.source = { path: '.' }
  s.platform = :ios, '16.4'
  s.static_framework = true
  s.source_files = ['trunker_opus.{h,c}'] + sources
  s.public_header_files = 'trunker_opus.h'
  s.preserve_paths = 'opus/**/*'
  s.compiler_flags = '-DOPUS_BUILD', '-DVAR_ARRAYS', '-DENABLE_HARDENING', '-DDISABLE_DEBUG_FLOAT',
                     '-DHAVE_LRINT', '-DHAVE_LRINTF', "-DPACKAGE_VERSION='\"#{OPUS_VERSION}\"'", '-w'
  s.pod_target_xcconfig = {
    'DEFINES_MODULE' => 'YES',
    'HEADER_SEARCH_PATHS' => ['', '/include', '/celt', '/silk', '/silk/float'].map { |path| "\"$(PODS_TARGET_SRCROOT)/opus#{path}\"" }.join(' '),
    # A debug build decodes too slowly for a busy minute otherwise.
    'GCC_OPTIMIZATION_LEVEL' => '2',
  }
end

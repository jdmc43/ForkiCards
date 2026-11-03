Pod::Spec.new do |spec|
  spec.name = 'AnkiCore'
  spec.version = '0.1.0'
  spec.summary = 'React Native bridge to Anki’s Rust core'
  spec.homepage = 'https://github.com/'
  spec.license = { :type => 'AGPL-3.0-or-later', :file => 'COPYING' }
  spec.author = 'ForkiCards contributors'
  spec.source = { :path => '.' }
  spec.platform = :ios, '15.1'

  spec.source_files = 'ios/AnkiCore/**/*.{h,mm}'
  spec.private_header_files = 'ios/AnkiCore/**/*.h'
  spec.preserve_paths = [
    'rust/anki-core/**/*',
    'vendor/anki/**/*',
    'scripts/build-rust-for-xcode.sh',
  ]

  spec.dependency 'React-Core'
  spec.dependency 'ReactCodegen'
  # react-native-sound 0.13 uses AVAudioSession but does not declare
  # AVFoundation in its own podspec. Keep the app-level framework link
  # persistent here instead of patching generated node_modules content.
  spec.frameworks = 'AVFoundation', 'AudioToolbox', 'Security', 'SystemConfiguration'
  spec.libraries = 'c++', 'z'
  spec.pod_target_xcconfig = {
    'HEADER_SEARCH_PATHS' => '$(inherited) "$(PODS_TARGET_SRCROOT)/rust/anki-core/include"',
  }

  rust_archive = '$(PODS_CONFIGURATION_BUILD_DIR)/AnkiCore/libanki_core.a'
  spec.user_target_xcconfig = {
    'OTHER_LDFLAGS' => "$(inherited) \"#{rust_archive}\"",
  }

  # Xcode skips script phases when every declared input predates the output.
  # Track all Rust/protobuf sources instead of a hand-picked subset: otherwise
  # editing a module such as media_download.rs can silently relink a stale
  # libanki_core.a into a newly built app.
  rust_source_inputs = Dir.glob([
    File.join(__dir__, 'rust/anki-core/src/**/*.rs'),
    File.join(__dir__, 'vendor/anki/rslib/src/**/*.rs'),
    File.join(__dir__, 'vendor/anki/rslib/proto/**/*.{rs,proto}'),
    File.join(__dir__, 'vendor/anki/rslib/build.rs'),
    File.join(__dir__, 'vendor/anki/rslib/proto/build.rs'),
  ]).sort.map { |path| path.sub(__dir__, '${PODS_TARGET_SRCROOT}') }

  spec.script_phase = {
    :name => 'Build Anki Rust core',
    :script => '"${PODS_TARGET_SRCROOT}/scripts/build-rust-for-xcode.sh"',
    :execution_position => :before_compile,
    :input_files => [
      '${PODS_TARGET_SRCROOT}/rust/anki-core/Cargo.toml',
      '${PODS_TARGET_SRCROOT}/rust/anki-core/Cargo.lock',
    ] + rust_source_inputs,
    :output_files => [
      rust_archive,
    ],
  }
end

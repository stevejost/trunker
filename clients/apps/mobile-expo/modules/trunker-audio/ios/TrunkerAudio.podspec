Pod::Spec.new do |s|
  s.name = 'TrunkerAudio'
  s.version = '0.1.0'
  s.summary = "trunker's native half on iOS: Opus, the sound output, and playing with the screen locked"
  s.homepage = 'https://github.com/stevejost/trunker'
  s.license = 'MIT OR Apache-2.0'
  s.author = 'trunker'
  s.source = { path: '.' }
  s.platform = :ios, '16.4'
  s.swift_version = '5.9'
  s.static_framework = true
  s.source_files = '*.swift', 'Logic/*.swift'
  s.exclude_files = 'Package.swift'
  s.frameworks = 'AudioToolbox', 'AVFAudio', 'MediaPlayer', 'Network'
  s.dependency 'ExpoModulesCore'
  s.dependency 'TrunkerOpus'
  s.pod_target_xcconfig = { 'DEFINES_MODULE' => 'YES' }
end

# Regenerates the transcription fixtures from phrases.txt with Windows' built-in speech
# synthesizer (System.Speech, offline). Output: one 16 kHz mono 16-bit WAV per line.
#
#   powershell -ExecutionPolicy Bypass -File crates/voice/tests/fixtures/make_fixtures.ps1

Add-Type -AssemblyName System.Speech
$dir = Split-Path -Parent $MyInvocation.MyCommand.Path
$format = New-Object System.Speech.AudioFormat.SpeechAudioFormatInfo(16000,
    [System.Speech.AudioFormat.AudioBitsPerSample]::Sixteen,
    [System.Speech.AudioFormat.AudioChannel]::Mono)

foreach ($line in Get-Content (Join-Path $dir 'phrases.txt')) {
    if ($line -match '^\s*(#|$)') { continue }
    $parts = $line -split '\|' | ForEach-Object { $_.Trim() }
    $name, $voice, $spoken = $parts[0], $parts[1], $parts[2]
    $synth = New-Object System.Speech.Synthesis.SpeechSynthesizer
    $synth.SelectVoice("Microsoft $voice Desktop")
    $synth.Rate = 1
    $path = Join-Path $dir "$name.wav"
    $synth.SetOutputToWaveFile($path, $format)
    $synth.Speak($spoken)
    $synth.Dispose()
    '{0,-18} {1,6} bytes  "{2}"' -f "$name.wav", (Get-Item $path).Length, $spoken
}

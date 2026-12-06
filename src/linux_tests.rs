//! Linux-specific unit and live system verification tests.

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::{Path, PathBuf};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    fn unique_tmp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "txplayer_linux_{tag}_{}_{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn linux_proc_meminfo_reports_positive_ram() {
        let ram = crate::audio::available_system_ram_bytes();
        assert!(
            ram.is_some_and(|b| b > 64 * 1024 * 1024),
            "expected /proc/meminfo MemAvailable > 64 MB on Linux, got {ram:?}"
        );
    }

    #[test]
    fn linux_xdg_data_and_cover_directories_are_valid() {
        let data = crate::library::data_directory();
        let cover = crate::library::cover_directory();
        assert!(
            data.ends_with("TxPlayer"),
            "data_directory = {}",
            data.display()
        );
        assert!(
            cover.ends_with(Path::new("TxPlayer").join("covers")),
            "cover_directory = {}",
            cover.display()
        );
        assert_eq!(crate::platform::AUDIO_BACKEND_NAME, "ALSA / PipeWire");
        assert_eq!(crate::platform::FILE_MANAGER_NAME, "Files");
        assert_eq!(crate::platform::MOD_SHORT, "Ctrl+");
    }

    #[test]
    fn linux_alsa_virtual_plugin_filter_keeps_real_outputs() {
        assert!(crate::audio::is_linux_virtual_alsa_plugin(
            "Discard all samples (playback) or generate zero samples (capture)"
        ));
        assert!(crate::audio::is_linux_virtual_alsa_plugin(
            "Plugin for channel upmix (4,6,8)"
        ));
        assert!(crate::audio::is_linux_virtual_alsa_plugin(
            "Rate Converter Plugin Using Speex Resampler"
        ));
        assert!(crate::audio::is_linux_virtual_alsa_plugin(
            "Open Sound System"
        ));
        assert!(!crate::audio::is_linux_virtual_alsa_plugin(
            "Default ALSA Output (currently PipeWire Media Server)"
        ));
        assert!(!crate::audio::is_linux_virtual_alsa_plugin(
            "PipeWire Sound Server"
        ));
        assert!(!crate::audio::is_linux_virtual_alsa_plugin(
            "PulseAudio Sound Server"
        ));
        assert!(!crate::audio::is_linux_virtual_alsa_plugin(
            "sof-hda-dsp, HDMI 1"
        ));
    }

    #[test]
    fn linux_platform_reveal_fallback_and_file_uri_encoding() {
        assert_eq!(
            crate::platform::linux_reveal_fallback_dir(Path::new("relative_track.flac")),
            Path::new(".")
        );
        assert_eq!(
            crate::platform::linux_reveal_fallback_dir(Path::new("/home/j/Music/track.flac")),
            Path::new("/home/j/Music")
        );
        assert_eq!(
            crate::platform::linux_path_to_file_uri(Path::new("/home/j/My Music/01 #Nocturne.flac")),
            Some("file:///home/j/My%20Music/01%20%23Nocturne.flac".to_string())
        );
        assert_eq!(
            crate::platform::linux_path_to_file_uri(Path::new("relative/file.flac")),
            None
        );
    }

    #[test]
    fn linux_sidecar_cover_lookup_is_case_insensitive() {
        let dir = unique_tmp_dir("sidecar");
        let audio = dir.join("01 Track.flac");
        let cover = dir.join("COVER.JPG");
        fs::write(&audio, b"stub").unwrap();
        fs::write(&cover, b"stubjpg").unwrap();

        let found = crate::metadata::find_sidecar_cover(&audio);
        assert_eq!(found, Some(cover));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn linux_playlist_import_decodes_file_uris_and_windows_backslashes() {
        let dir = unique_tmp_dir("playlist");
        let sub = dir.join("Disc 1");
        fs::create_dir_all(&sub).unwrap();
        let t1 = dir.join("01 My Track.flac");
        let t2 = sub.join("02 Windows Rel.flac");
        fs::write(&t1, b"stub").unwrap();
        fs::write(&t2, b"stub").unwrap();

        let uri = crate::platform::linux_path_to_file_uri(&t1).unwrap();
        let uri_localhost = uri.replacen("file://", "file://localhost", 1);
        let m3u = dir.join("test.m3u8");
        fs::write(
            &m3u,
            format!("#EXTM3U\n{uri_localhost}\nDisc 1\\02 Windows Rel.flac\nhttps://example.com/stream\n"),
        )
        .unwrap();

        let imported = crate::playlist_io::import_playlist_paths(&m3u).unwrap();
        assert_eq!(imported, vec![t1, t2]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn linux_cue_resolves_windows_backslash_and_uppercase_transcoded_audio() {
        let dir = unique_tmp_dir("cue_case");
        // Write a tiny valid 1-second 44.1kHz stereo WAV named in UPPERCASE while CUE points to `C:\Rip\ALBUM.WAV` / `.wav`
        let wav_path = dir.join("MY_ALBUM.WAV");
        let mut wav = Vec::new();
        let num_frames: u32 = 4410;
        let data_bytes = num_frames * 4;
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&44100u32.to_le_bytes());
        wav.extend_from_slice(&(44100u32 * 4).to_le_bytes());
        wav.extend_from_slice(&4u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_bytes.to_le_bytes());
        wav.resize(wav.len() + data_bytes as usize, 0);
        fs::write(&wav_path, &wav).unwrap();

        let cue_path = dir.join("album.cue");
        fs::write(
            &cue_path,
            "PERFORMER \"Linux Test\"\nTITLE \"Case Test\"\nFILE \"C:\\Rips\\my_album.flac\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"Opening\"\n    INDEX 01 00:00:00\n",
        )
        .unwrap();

        let (tracks, referenced) = crate::cue::read_cue_tracks(&cue_path, &dir).unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].title, "Opening");
        assert!(referenced.contains(&wav_path));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn linux_symlinked_music_root_folder_is_scanned() {
        let dir = unique_tmp_dir("symlink_root");
        let real_music = dir.join("real_nas_music");
        fs::create_dir_all(&real_music).unwrap();
        let track = real_music.join("01 Symphony.flac");
        fs::write(&track, b"stub").unwrap();

        let link_music = dir.join("MusicLink");
        symlink(&real_music, &link_music).unwrap();

        let (audio_files, _) = crate::library::collect_supported_files(&link_music);
        assert_eq!(audio_files.len(), 1, "symlinked root music folder must be scanned");
        assert!(audio_files[0].ends_with("01 Symphony.flac"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn linux_single_instance_ipc_sets_owner_only_permissions_and_roundtrips() {
        let dir = unique_tmp_dir("ipc");
        let port_file = dir.join("instance.port");

        let server = crate::ipc::SingleInstanceServer::start(port_file.clone())
            .expect("IPC server should bind on 127.0.0.1");

        let mode = fs::metadata(&port_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "instance.port must be owner-only (0600) on Linux");

        let sent = vec![dir.join("01 Track.flac"), dir.join("02 Track.flac")];
        assert!(crate::ipc::try_forward_to_running_instance(&port_file, &sent));

        let received = server
            .rx
            .recv_timeout(Duration::from_secs(2))
            .expect("IPC server should receive forwarded paths");
        assert_eq!(received, sent);

        drop(server);
        assert!(
            !port_file.exists(),
            "instance.port should be cleaned up on server drop"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn linux_desktop_entry_matches_app_id_and_mime_types() {
        let desktop = include_str!("../packaging/linux/txplayer.desktop");
        assert!(desktop.contains("Exec=txplayer %F"));
        assert!(desktop.contains("Icon=txplayer"));
        assert!(desktop.contains("StartupWMClass=txplayer"));
        assert!(desktop.contains("audio/flac;"));
        assert!(desktop.contains("audio/x-dsf;"));
        assert!(desktop.contains("application/x-cue;"));
        assert!(desktop.contains("audio/x-mpegurl;"));
    }

    #[test]
    #[ignore = "Live Linux hardware/audio/tool probe — run with --ignored --nocapture"]
    fn live_linux_subsystems_probe() {
        use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

        println!("=== 1. Filtered Linux Audio Devices ===");
        let default_name = crate::audio::default_output_device_name();
        let devices = crate::audio::list_output_devices();
        println!("Default device: {default_name:?}");
        println!("Filtered devices ({}):", devices.len());
        for (i, d) in devices.iter().enumerate() {
            println!("  [{i}] {d}");
        }
        assert!(!devices.is_empty());

        println!("\n=== 2. AudioHandle Play -> Pause -> Verify Zero Drain / Zero Skip ===");
        let test_flac = Path::new("/tmp/txplayer_linux_tests/test_44k16.flac");
        if test_flac.is_file() {
            let audio = crate::audio::AudioHandle::spawn();
            audio.set_volume(0.0);
            audio.play_spec(crate::audio::PlaybackSpec {
                path: test_flac.to_path_buf(),
                title: "Linux Test".into(),
                artist: "QA".into(),
                album: "Linux".into(),
                cover_path: None,
                cue_start: 0.0,
                cue_end: None,
                start_offset: 0.0,
                start_paused: false,
                rg_gain_linear: 1.0,
                rg_gain_db: None,
            });
            let mut started = false;
            let mut last_pos = 0.0;
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            while std::time::Instant::now() < deadline {
                while let Some(ev) = audio.try_event() {
                    match ev {
                        crate::audio::AudioEvent::Started {
                            source_sample_rate,
                            output_sample_rate,
                            output_format,
                            device_name,
                            ..
                        } => {
                            println!(
                                "Started: {source_sample_rate}->{output_sample_rate} Hz ({output_format}) on {device_name}"
                            );
                            started = true;
                        }
                        crate::audio::AudioEvent::Position(p) => last_pos = p,
                        crate::audio::AudioEvent::Error(e) => panic!("Audio error: {e}"),
                        _ => {}
                    }
                }
                if started && last_pos > 0.25 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(started, "audio playback must start");
            let pos_before_pause = last_pos;
            audio.pause();
            // Sleep 1.0s while paused — with software-guarded pause, ring buffer MUST NOT drain!
            std::thread::sleep(Duration::from_millis(1000));
            audio.resume();
            std::thread::sleep(Duration::from_millis(250));
            while let Some(ev) = audio.try_event() {
                if let crate::audio::AudioEvent::Position(p) = ev {
                    last_pos = p;
                }
            }
            let delta = last_pos - pos_before_pause;
            println!(
                "pos_before_pause={pos_before_pause:.3}s, after 1.0s pause + 0.25s resume={last_pos:.3}s (delta={delta:.3}s)"
            );
            assert!(
                delta < 0.65,
                "Ring buffer drained while paused! Expected delta ~0.25s, got {delta:.3}s"
            );
            audio.stop();
        }

        println!("\n=== 3. External Tools, Archive, Tagger, Converter, Network ===");
        let health = crate::tagger::detect_tool_health();
        assert!(health.ffmpeg_path.is_some(), "ffmpeg should be found");
        assert!(health.curl_available, "curl should be found");
        println!(
            "Tools OK: ffmpeg={:?}, fpcalc={:?}, curl={}",
            health.ffmpeg_path, health.fpcalc_path, health.curl_available
        );

        let host = cpal::default_host();
        if let Some(dev) = host.default_output_device() {
            let cfg = dev.default_output_config().unwrap();
            let stream = dev
                .build_output_stream(
                    cfg.config(),
                    |data: &mut [f32], _| data.fill(0.0),
                    |_| {},
                    None,
                )
                .unwrap();
            assert!(stream.play().is_ok());
        }

        let tls_check =
            crate::stream_source::http_get_body("https://example.com", Duration::from_secs(5));
        assert!(tls_check.is_ok(), "native-tls HTTPS failed: {tls_check:?}");
        println!("HTTPS native-tls OK ({} bytes)", tls_check.unwrap().len());
    }
}

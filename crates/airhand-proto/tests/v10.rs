//! 当前 v10 格式的固定字节样例，覆盖握手、流头、CBOR 消息和媒体包头。
use airhand_proto::handshake::{
    Confirm, ControllerIntro, HandshakeInit, HostVerdict, Pattern, Refusal,
};
use airhand_proto::media::VideoHeader;
use airhand_proto::minicbor::{Decode, Encode};
use airhand_proto::session::*;
use airhand_proto::signal::{
    ClientHello, ClientMsg, DevicePresence, ServerHello, ServerMsg, WatchedDevice,
};
use airhand_proto::{Role, SESSION_VERSION, SessionHeader, SessionLane, framing};

fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

fn golden<T: Encode<()> + for<'b> Decode<'b, ()>>(value: T, expected: &str) {
    let wire = framing::to_vec(&value);
    assert_eq!(hex(&wire), expected);
    let decoded: T = framing::decode_known(&wire).unwrap();
    assert_eq!(framing::to_vec(&decoded), wire);
}

#[test]
fn signal_and_handshake_layout() {
    golden(
        ClientHello::new(Role::Host, "PC".into(), "W".into()),
        "840a006250436157",
    );
    golden(ServerHello::new(None), "810a");
    golden(ServerHello::new(Some(0)), "820a00");
    golden(
        ClientMsg::Register {
            reclaim: None,
            keep: true,
            rekey: false,
        },
        "820183f6f5f4",
    );
    golden(
        ClientMsg::Connect {
            req_id: 7,
            code: 123456,
            resume: None,
            init: vec![1, 2],
        },
        "820284071a0001e240f6420102",
    );
    golden(
        ClientMsg::Rekey { secret: [7; 16] },
        "8204815007070707070707070707070707070707",
    );
    golden(
        ClientMsg::WatchDevices {
            generation: 9,
            devices: vec![WatchedDevice {
                code: 123456,
                resume: [7; 16],
            }],
        },
        "8206820981821a0001e2405007070707070707070707070707070707",
    );
    golden(
        ServerMsg::DevicePresence(DevicePresence {
            generation: 9,
            online: vec![123456],
            offline: vec![],
        }),
        "8208818309811a0001e24080",
    );
    golden(
        HandshakeInit {
            pattern: Pattern::Known,
            pake: None,
            noise: vec![1, 2, 3],
        },
        "a200000243010203",
    );
    golden(
        ControllerIntro {
            version: SESSION_VERSION,
            name: "PC".into(),
            os: "W".into(),
            settings: QualitySettings::default(),
            audio: true,
            view: vec![],
            mode: airhand_proto::handshake::SessionMode::Desktop,
            cursor_pos: false,
        },
        "8601625043615785181e190fa0190438f500f580",
    );
    golden(
        ControllerIntro {
            version: SESSION_VERSION,
            name: "PC".into(),
            os: "W".into(),
            settings: QualitySettings::default(),
            audio: false,
            view: vec![],
            mode: airhand_proto::handshake::SessionMode::Application,
            cursor_pos: false,
        },
        "8701625043615785181e190fa0190438f500f48002",
    );
    golden(
        HostVerdict {
            version: SESSION_VERSION,
            refused: None,
        },
        "8101",
    );
    golden(
        HostVerdict {
            version: SESSION_VERSION,
            refused: Some(Refusal::PairingRequired),
        },
        "820101",
    );
    golden(Confirm::default(), "a0");
}

#[test]
fn session_messages_layout() {
    golden(HostDatagram::Pong { t: 99 }, "8200811863");
    golden(HostDatagram::Probe { t: 7 }, "82018107");
    golden(ControllerDatagram::Ping { t: 5 }, "82008105");
    golden(ControllerDatagram::Echo { t: 7 }, "82028107");
    golden(
        ControllerDatagram::Ack {
            seq: 99,
            arrived: 1000,
            stream: 0,
        },
        "82018218631903e8",
    );
    golden(HostMsg::Bye(ByeReason::Kicked), "82098100");
    golden(HostMsg::Clipboard { text: "hi".into() }, "820881626869");
    golden(
        HostMsg::Cursor {
            visibility: CursorVisibility::Hidden,
            shape: None,
        },
        "82078100",
    );
    let reference = CursorRef {
        slot: 2,
        generation: 7,
    };
    golden(
        HostMsg::Cursor {
            visibility: CursorVisibility::Shown,
            shape: Some(reference),
        },
        "82078201820207",
    );
    golden(
        HostMsg::Cursor {
            visibility: CursorVisibility::InFrame,
            shape: None,
        },
        "82078102",
    );
    golden(
        HostMsg::CursorImage {
            reference,
            image: CursorShape {
                width: 1,
                height: 1,
                hot_x: 0,
                hot_y: 0,
                rgba: vec![1, 2, 3, 4],
            },
        },
        "820a8282020785010100004401020304",
    );
    golden(
        ControllerMsg::Input {
            t: 5,
            events: vec![InputEvent::ReleaseAll],
        },
        "8201820581820680",
    );
    golden(
        ControllerMsg::RequestKeyframe {
            after: 5,
            stream: 0,
        },
        "82048105",
    );
    golden(
        HostMsg::Mic {
            state: MicState::Ready,
            detail: None,
            driver_state: None,
            can_install_driver: false,
        },
        "820c8102",
    );
    golden(
        HostMsg::Mic {
            state: MicState::Failed,
            detail: Some("x".into()),
            driver_state: None,
            can_install_driver: false,
        },
        "820c82046178",
    );
    for (state, bytes) in [
        (MicState::SteamMissing, "820c8105"),
        (MicState::Preparing, "820c8106"),
        (MicState::SetupFailed, "820c8107"),
    ] {
        golden(
            HostMsg::Mic {
                state,
                detail: None,
                driver_state: None,
                can_install_driver: false,
            },
            bytes,
        );
    }
    golden(ControllerMsg::Mic { enabled: true }, "820a81f5");
    for (state, bytes) in [
        (PrivacyState::Unsupported, "820e8100"),
        (PrivacyState::Off, "820e8101"),
        (PrivacyState::On, "820e8102"),
    ] {
        golden(
            HostMsg::Privacy {
                state,
                detail: None,
            },
            bytes,
        );
    }
    golden(
        HostMsg::Privacy {
            state: PrivacyState::Failed,
            detail: Some("x".into()),
        },
        "820e82036178",
    );
    golden(ControllerMsg::Privacy { enabled: true }, "820d81f5");
    golden(ControllerMsg::Privacy { enabled: false }, "820d81f4");
    for (action, bytes) in [
        (PowerAction::Lock, "820e8100"),
        (PowerAction::Sleep, "820e8101"),
        (PowerAction::Reboot, "820e8102"),
        (PowerAction::Shutdown, "820e8103"),
    ] {
        golden(ControllerMsg::Power { action }, bytes);
    }
    golden(
        ControllerMsg::LockOnDisconnect { enabled: true },
        "820f81f5",
    );
    golden(
        ControllerMsg::LockOnDisconnect { enabled: false },
        "820f81f4",
    );
    golden(
        HostMsg::Notice(Some(Notice::PrivacyLocalExit)),
        "820581820780",
    );
    golden(
        HostMsg::Notice(Some(Notice::ProtectedSystemPrompt)),
        "820581820880",
    );
    golden(
        HostMsg::Gamepad {
            state: GamepadSupport::Ready,
            detail: None,
        },
        "82181a8103",
    );
    golden(
        HostMsg::Gamepad {
            state: GamepadSupport::Failed,
            detail: Some("x".into()),
        },
        "82181a82046178",
    );
    golden(
        HostMsg::Rumble {
            pad: 1,
            large: 200,
            small: 0,
        },
        "82181b830118c800",
    );
    golden(
        ControllerMsg::Input {
            t: 5,
            events: vec![
                InputEvent::Gamepad {
                    pad: 0,
                    buttons: gamepad_buttons::A,
                    left_trigger: 255,
                    right_trigger: 0,
                    left_x: -1,
                    left_y: 1,
                    right_x: 0,
                    right_y: 0,
                },
                InputEvent::GamepadRemoved { pad: 2 },
            ],
        },
        "82018205828209880019100018ff0020010000820a8102",
    );
}

#[test]
fn lane_headers_keep_their_wire_encoding() {
    let id = 0x0102_0304_0506_0708;
    assert_eq!(
        hex(&SessionHeader::new(id, SessionLane::Control).encode()),
        "080706050403020100"
    );
    assert_eq!(
        hex(&SessionHeader::new(id, SessionLane::Bulk).encode()),
        "080706050403020101"
    );
    assert_eq!(
        hex(&SessionHeader::new(id, SessionLane::Video(0)).encode()),
        "080706050403020102"
    );
}

#[test]
fn the_reference_extension_keeps_its_wire_encoding() {
    let h = VideoHeader {
        seq: 0x10,
        stream: 0,
        key: false,
        codec: Codec::H264,
        width: 8,
        height: 4,
        capture_us: 1,
        reference: Some(0x0f),
    };
    assert_eq!(
        hex(&h.encode()),
        "0100001e100000000800040000000000010000000000000001040f000000"
    );
}

#[test]
fn frames_messages_keep_their_wire_encoding() {
    assert_eq!(
        hex(&framing::to_vec(&ControllerDatagram::Lost {
            decoded: 99,
            stream: 0
        })),
        "8203811863"
    );
}

#[test]
fn multi_display_formats_keep_their_wire_encoding() {
    assert_eq!(airhand_proto::MAX_STREAMS, 4);
    // 画面的第 1 路是 3 号通道
    let h = SessionHeader::new(0x0102_0304_0506_0708, SessionLane::Video(1));
    assert_eq!(hex(&h.encode()), "080706050403020103");
    // 画面包头的第 12 个字节
    let v = VideoHeader {
        seq: 1,
        stream: 2,
        key: true,
        codec: Codec::H264,
        width: 8,
        height: 4,
        capture_us: 1,
        reference: None,
    };
    assert_eq!(
        hex(&v.encode()),
        "010100180100000008000400020000000100000000000000"
    );
    let ack = ControllerDatagram::Ack {
        seq: 5,
        arrived: 6,
        stream: 1,
    };
    assert_eq!(
        hex(&framing::to_vec(&ack)),
        "8201830506 01".replace(' ', "")
    );
    let lost = ControllerDatagram::Lost {
        decoded: 7,
        stream: 3,
    };
    assert_eq!(hex(&framing::to_vec(&lost)), "8203820703");
    let keyframe = ControllerMsg::RequestKeyframe {
        after: 5,
        stream: 2,
    };
    assert_eq!(hex(&framing::to_vec(&keyframe)), "8204820502");
    let view = ControllerMsg::View {
        streams: vec![
            StreamView::display(1),
            StreamView {
                display: 0,
                max_short: 720,
            },
        ],
    };
    assert_eq!(
        hex(&framing::to_vec(&view)),
        "820b81828201008200 1902d0".replace(' ', "")
    );
    let mv = ControllerMsg::Input {
        t: 0,
        events: vec![InputEvent::MouseMove {
            x: 0.5,
            y: 0.25,
            stream: 1,
            window_id: None,
        }],
    };
    assert_eq!(
        hex(&framing::to_vec(&mv)),
        "8201820081820083fa3f000000fa3e80000001"
    );
}

#[test]
fn file_formats_keep_their_wire_encoding() {
    use airhand_proto::files::{FileEntry, FileError, FileKind, FileMsg, reset};
    // 文件通道编号为 6。
    let h = SessionHeader::new(0x0102_0304_0506_0708, SessionLane::File);
    assert_eq!(hex(&h.encode()), "080706050403020106");
    assert_eq!((reset::CANCELLED, reset::RELAY_LIMIT), (0x10, 0x20));
    let offer = HostMsg::Files(Some(FileMsg::Offer {
        clip: 1,
        items: vec![FileEntry {
            path: vec!["a".into()],
            kind: FileKind::File,
            size: 3,
            mtime: None,
            target: None,
        }],
        stage_for_paste: false,
    }));
    assert_eq!(
        hex(&framing::to_vec(&offer)),
        "820d818200820181838161610003"
    );
    let fetch = ControllerMsg::Files(Some(FileMsg::Fetch {
        fetch: 2,
        clip: 1,
        path: vec!["a".into()],
        offset: 0,
        size: 3,
        mtime: Some(4),
        until: 5,
    }));
    assert_eq!(
        hex(&framing::to_vec(&fetch)),
        "820c818204870201816161000304 05".replace(' ', "")
    );
    let failed = HostMsg::Files(Some(FileMsg::Failed {
        fetch: 2,
        error: FileError::TooLarge,
    }));
    assert_eq!(hex(&framing::to_vec(&failed)), "820d818207820204");
}

#[test]
fn stream_reports_and_quality_keep_their_wire_encoding() {
    let report = VideoReport {
        frames: 60,
        stalled: 2,
    };
    let first = ControllerDatagram::Report { report, stream: 0 };
    assert_eq!(hex(&framing::to_vec(&first)), "82048182183c02");
    let second = ControllerDatagram::Report { report, stream: 2 };
    assert_eq!(hex(&framing::to_vec(&second)), "82048282183c0202");
    let quality = QualitySettings::default();
    assert_eq!(
        hex(&framing::to_vec(&ControllerMsg::Settings(quality))),
        "82038185181e190fa0190438f500"
    );
    let cursor = QualitySettings {
        draw_cursor: true,
        ..quality
    };
    assert_eq!(
        hex(&framing::to_vec(&ControllerMsg::Settings(cursor))),
        "82038186181e190fa0190438f500f5"
    );
}

#[test]
fn mcp_v2_co_control_messages_roundtrip_and_preserve_038_compat() {
    use airhand_proto::session::{ClipboardKind, SystemStatusReply};

    // Simulate a 0.3.8 8-element SystemStatusReply array on the wire
    #[derive(minicbor::Encode, minicbor::Decode, Debug, PartialEq, Eq)]
    struct LegacyStatus038 {
        #[n(0)]
        req_id: u32,
        #[n(1)]
        locked: bool,
        #[n(2)]
        uac_prompt: bool,
        #[n(3)]
        user_logged_in: bool,
        #[n(4)]
        desktop_name: String,
        #[n(5)]
        caps_lock: bool,
        #[n(6)]
        sas_required: bool,
        #[n(7)]
        tray_ready: bool,
    }

    let legacy = LegacyStatus038 {
        req_id: 7,
        locked: false,
        uac_prompt: false,
        user_logged_in: true,
        desktop_name: "Default".into(),
        caps_lock: false,
        sas_required: false,
        tray_ready: true,
    };
    let legacy_bytes = minicbor::to_vec(&legacy).unwrap();
    let decoded_new: SystemStatusReply = minicbor::decode(&legacy_bytes).unwrap();
    assert_eq!(decoded_new.req_id, 7);
    assert_eq!(decoded_new.local_idle_ms, 0);
    assert_eq!(decoded_new.human_controllers, 0);
    assert_eq!(decoded_new.remote_human_idle_ms, 0);
    assert!(!decoded_new.display_settling);

    // 0.3.9+ -> 0.3.8 forward compatibility (trailing elements ignored by 0.3.8)
    let full = SystemStatusReply {
        req_id: 9,
        locked: true,
        uac_prompt: false,
        user_logged_in: true,
        desktop_name: "Winlogon".into(),
        caps_lock: true,
        sas_required: false,
        tray_ready: true,
        local_idle_ms: 360_000,
        human_controllers: 1,
        remote_human_idle_ms: 4_200,
        display_settling: true,
    };
    let full_bytes = minicbor::to_vec(&full).unwrap();
    let decoded_old: LegacyStatus038 = minicbor::decode(&full_bytes).unwrap();
    assert_eq!(decoded_old.req_id, 9);
    assert!(decoded_old.locked);
    assert!(decoded_old.caps_lock);

    let full_roundtrip: SystemStatusReply = minicbor::decode(&full_bytes).unwrap();
    assert_eq!(full_roundtrip, full);

    // ClipboardContent backward/forward compatibility and new ControllerMsg variants
    let clip_msg = HostMsg::ClipboardContent {
        req_id: 3,
        text: Some("hello".into()),
        error: None,
        kind: ClipboardKind::Text,
        image_dims: None,
    };
    let clip_wire = framing::to_vec(&clip_msg);
    match framing::decode_known::<HostMsg>(&clip_wire).unwrap() {
        HostMsg::ClipboardContent {
            req_id,
            text,
            error,
            kind,
            image_dims,
        } => {
            assert_eq!(req_id, 3);
            assert_eq!(text.as_deref(), Some("hello"));
            assert_eq!(error, None);
            assert_eq!(kind, ClipboardKind::Text);
            assert_eq!(image_dims, None);
        }
        other => panic!("unexpected decode: {other:?}"),
    }

    let set_mcp = ControllerMsg::SetMcpSession {
        read_only: true,
        clear_emergency: false,
    };
    assert_eq!(set_mcp.lane(), SessionLane::Control);
    let trans_clip = ControllerMsg::TransientClipboard {
        text: Some("paste".into()),
    };
    assert_eq!(trans_clip.lane(), SessionLane::Bulk);
}

#[test]
fn clipboard_image_offer_and_kind_preserve_039_wire_compat() {
    use airhand_proto::files::{FileEntry, FileKind, FileMsg};
    use airhand_proto::session::ClipboardKind;
    use minicbor::{Decode, Encode};

    // Simulated 0.3.9 FileMsg enum without #[n(8)] ImageOffer
    #[derive(Encode, Decode, Debug, PartialEq)]
    enum FileMsgV039 {
        #[n(0)]
        Offer {
            #[n(0)]
            clip: u32,
            #[n(1)]
            items: Vec<FileEntry>,
        },
        #[n(1)]
        Ready {
            #[n(0)]
            clip: u32,
        },
    }

    #[derive(Encode, Decode, Debug)]
    enum HostMsgV039 {
        #[n(13)]
        Files(#[cbor(n(0), with = "airhand_proto::cbor::opt", has_nil)] Option<FileMsgV039>),
        #[n(21)]
        ClipboardContent {
            #[n(0)]
            req_id: u32,
            #[n(1)]
            text: Option<String>,
            #[n(2)]
            error: Option<String>,
            #[cbor(n(3), default)]
            kind: ClipboardKind,
        },
    }

    let entry = FileEntry {
        path: vec!["clipboard.png".into()],
        kind: FileKind::File,
        size: 123_456,
        mtime: None,
        target: None,
    };
    let img_offer = FileMsg::ImageOffer {
        clip: 7,
        entry: entry.clone(),
        width: 2560,
        height: 1440,
    };
    assert_eq!(img_offer.lane(), SessionLane::Bulk);

    let wire = framing::to_vec(&HostMsg::Files(Some(img_offer.clone())));
    // 0.3.10 decodes full ImageOffer
    match framing::decode_known::<HostMsg>(&wire).unwrap() {
        HostMsg::Files(Some(decoded)) => assert_eq!(decoded, img_offer),
        other => panic!("expected ImageOffer, got {other:?}"),
    }
    // <= 0.3.9 decodes unknown FileMsg variant 8 cleanly as Files(None) via cbor::opt
    match framing::decode_known::<HostMsgV039>(&wire).unwrap() {
        HostMsgV039::Files(None) => {}
        other => panic!("expected 0.3.9 Files(None), got {other:?}"),
    }

    // ClipboardKind::Image + image_dims roundtrip and 0.3.9 forward/backward compat
    let img_clip = HostMsg::ClipboardContent {
        req_id: 11,
        text: None,
        error: None,
        kind: ClipboardKind::Image,
        image_dims: Some((1920, 1080)),
    };
    let img_clip_wire = framing::to_vec(&img_clip);
    match framing::decode_known::<HostMsg>(&img_clip_wire).unwrap() {
        HostMsg::ClipboardContent {
            req_id,
            text,
            error,
            kind,
            image_dims,
        } => {
            assert_eq!(req_id, 11);
            assert_eq!(text, None);
            assert_eq!(error, None);
            assert_eq!(kind, ClipboardKind::Image);
            assert_eq!(image_dims, Some((1920, 1080)));
        }
        other => panic!("unexpected decode: {other:?}"),
    }
    match framing::decode_known::<HostMsgV039>(&img_clip_wire).unwrap() {
        HostMsgV039::ClipboardContent { req_id, kind, .. } => {
            assert_eq!(req_id, 11);
            assert_eq!(kind, ClipboardKind::Image);
        }
        other => panic!("unexpected 0.3.9 decode: {other:?}"),
    }

    // HostMsg::Mic driver_state + can_install_driver + ControllerMsg::SetupMicDriver backward/forward compat
    #[derive(Encode, Decode, Debug)]
    enum LegacyHostMsgMic {
        #[n(12)]
        Mic {
            #[n(0)]
            state: MicState,
            #[n(1)]
            detail: Option<String>,
        },
    }
    #[derive(Encode, Decode, Debug)]
    enum LegacyControllerMsg {
        #[n(10)]
        Mic {
            #[n(0)]
            enabled: bool,
        },
    }

    let mac_mic = HostMsg::Mic {
        state: MicState::Ready,
        detail: None,
        driver_state: Some(airhand_proto::session::MicDriverState::Outdated),
        can_install_driver: true,
    };
    let mac_mic_wire = framing::to_vec(&mac_mic);
    match framing::decode_known::<HostMsg>(&mac_mic_wire).unwrap() {
        HostMsg::Mic {
            state,
            detail,
            driver_state,
            can_install_driver,
        } => {
            assert_eq!(state, MicState::Ready);
            assert_eq!(detail, None);
            assert_eq!(
                driver_state,
                Some(airhand_proto::session::MicDriverState::Outdated)
            );
            assert!(can_install_driver);
        }
        other => panic!("unexpected HostMsg::Mic decode: {other:?}"),
    }
    match framing::decode_known::<LegacyHostMsgMic>(&mac_mic_wire).unwrap() {
        LegacyHostMsgMic::Mic { state, detail } => {
            assert_eq!(state, MicState::Ready);
            assert_eq!(detail, None);
        }
    }
    let old_mic_wire = framing::to_vec(&LegacyHostMsgMic::Mic {
        state: MicState::Ready,
        detail: Some("legacy".into()),
    });
    match framing::decode_known::<HostMsg>(&old_mic_wire).unwrap() {
        HostMsg::Mic {
            state,
            detail,
            driver_state,
            can_install_driver,
        } => {
            assert_eq!(state, MicState::Ready);
            assert_eq!(detail.as_deref(), Some("legacy"));
            assert_eq!(driver_state, None);
            assert!(!can_install_driver);
        }
        other => panic!("unexpected legacy HostMsg::Mic decode: {other:?}"),
    }
    let future_drv_wire = framing::to_vec(&HostMsg::Mic {
        state: MicState::Ready,
        detail: None,
        driver_state: Some(airhand_proto::session::MicDriverState::Unknown(77)),
        can_install_driver: false,
    });
    match framing::decode_known::<HostMsg>(&future_drv_wire).unwrap() {
        HostMsg::Mic { driver_state, .. } => {
            assert_eq!(
                driver_state,
                Some(airhand_proto::session::MicDriverState::Unknown(77))
            );
        }
        other => panic!("unexpected future MicDriverState decode: {other:?}"),
    }

    let setup_wire = framing::to_vec(&ControllerMsg::SetupMicDriver);
    assert!(matches!(
        framing::decode_known::<ControllerMsg>(&setup_wire).unwrap(),
        ControllerMsg::SetupMicDriver
    ));
    assert!(matches!(
        framing::decode::<LegacyControllerMsg>(&setup_wire).unwrap(),
        framing::Decoded::Unknown(35)
    ));
}

#[test]
fn protected_system_prompt_notice_roundtrip_and_legacy_decode() {
    use minicbor::{Decode, Encode};

    #[derive(Encode, Decode, Debug, PartialEq, Eq)]
    enum LegacyNoticeV0524 {
        #[n(0)]
        NoDisplays,
        #[n(1)]
        Wayland,
        #[n(2)]
        CaptureFailed {
            #[n(0)]
            detail: String,
        },
        #[n(3)]
        CaptureRecovered,
        #[n(4)]
        AudioFailed {
            #[n(0)]
            detail: String,
        },
        #[n(5)]
        AudioRecovered,
        #[n(6)]
        MissingPermissions {
            #[n(0)]
            screen: bool,
            #[n(1)]
            input: bool,
        },
        #[n(7)]
        PrivacyLocalExit,
    }

    #[derive(Encode, Decode, Debug, PartialEq, Eq)]
    enum LegacyHostMsgV0524 {
        #[n(5)]
        Notice(#[cbor(n(0), with = "airhand_proto::cbor::opt", has_nil)] Option<LegacyNoticeV0524>),
    }

    let msg = HostMsg::Notice(Some(Notice::ProtectedSystemPrompt));
    assert_eq!(msg.lane(), SessionLane::Control);
    let wire = framing::to_vec(&msg);
    assert_eq!(hex(&wire), "820581820880");

    // Current decoder roundtrips ProtectedSystemPrompt cleanly.
    match framing::decode_known::<HostMsg>(&wire).unwrap() {
        HostMsg::Notice(Some(Notice::ProtectedSystemPrompt)) => {}
        other => panic!("expected ProtectedSystemPrompt, got {other:?}"),
    }

    // Legacy controllers without n(8) decode unknown Notice cleanly as None via cbor::opt.
    assert_eq!(
        framing::decode_known::<LegacyHostMsgV0524>(&wire).unwrap(),
        LegacyHostMsgV0524::Notice(None)
    );
}

#[test]
fn v040_tools_virtual_display_term_tunnel_fs_roundtrip_and_lane_routing() {
    use airhand_proto::tools::{
        FsCtrlMsg, FsHostMsg, FsItem, TermCtrlMsg, TermHostMsg, TunnelCtrlMsg, TunnelHostMsg,
        VirtualDisplayReply, VirtualDisplayReq, VirtualDisplayState,
    };

    // 1. ViewOnly + VirtualDisplay roundtrip on Control lane
    let vo = ControllerMsg::SetViewOnly { view_only: true };
    assert_eq!(vo.lane(), SessionLane::Control);
    let vd_req = ControllerMsg::VirtualDisplay(VirtualDisplayReq {
        enabled: true,
        width: 2360,
        height: 1640,
        hi_dpi: true,
        refresh_hz: 60,
        keep_warm: None,
        placement: None,
    });
    assert_eq!(vd_req.lane(), SessionLane::Control);
    let vd_wire = framing::to_vec(&vd_req);
    assert!(matches!(
        framing::decode_known::<ControllerMsg>(&vd_wire).unwrap(),
        ControllerMsg::VirtualDisplay(VirtualDisplayReq {
            enabled: true,
            width: 2360,
            height: 1640,
            hi_dpi: true,
            refresh_hz: 60,
            keep_warm: None,
            placement: None,
        })
    ));
    let vd_warm = ControllerMsg::VirtualDisplay(VirtualDisplayReq {
        enabled: true,
        width: 1194,
        height: 834,
        hi_dpi: true,
        refresh_hz: 60,
        keep_warm: Some(true),
        placement: Some("bottom:0.50".into()),
    });
    assert!(matches!(
        framing::decode_known::<ControllerMsg>(&framing::to_vec(&vd_warm)).unwrap(),
        ControllerMsg::VirtualDisplay(VirtualDisplayReq {
            keep_warm: Some(true),
            placement: Some(ref p),
            ..
        }) if p == "bottom:0.50"
    ));

    let vd_rep = HostMsg::VirtualDisplay(VirtualDisplayReply {
        state: VirtualDisplayState::Active,
        display_index: Some(1),
        width: 2360,
        height: 1640,
        hi_dpi: true,
        detail: None,
        refresh_hz: Some(60),
    });
    assert_eq!(vd_rep.lane(), SessionLane::Control);
    assert!(matches!(
        framing::decode_known::<HostMsg>(&framing::to_vec(&vd_rep)).unwrap(),
        HostMsg::VirtualDisplay(VirtualDisplayReply {
            state: VirtualDisplayState::Active,
            display_index: Some(1),
            refresh_hz: Some(60),
            ..
        })
    ));

    // VirtualDisplayReply backward compatibility: None omits n(6) in CBOR and refreshHz in JSON;
    // legacy payloads without refresh_hz decode cleanly to refresh_hz: None.
    let vd_off = VirtualDisplayReply {
        state: VirtualDisplayState::Off,
        display_index: None,
        width: 0,
        height: 0,
        hi_dpi: false,
        detail: None,
        refresh_hz: None,
    };
    let vd_off_json = serde_json::to_string(&vd_off).unwrap();
    assert!(
        !vd_off_json.contains("refreshHz"),
        "None refresh_hz must be omitted from JSON: {vd_off_json}"
    );
    let legacy_json = r#"{"state":"active","displayIndex":1,"width":2360,"height":1640,"hiDpi":true,"detail":null}"#;
    let decoded_legacy_json: VirtualDisplayReply = serde_json::from_str(legacy_json).unwrap();
    assert_eq!(decoded_legacy_json.refresh_hz, None);

    let vd_fallback = VirtualDisplayReply {
        state: VirtualDisplayState::Active,
        display_index: Some(1),
        width: 2360,
        height: 1640,
        hi_dpi: true,
        detail: None,
        refresh_hz: Some(60),
    };
    let vd_fallback_json = serde_json::to_string(&vd_fallback).unwrap();
    assert!(
        vd_fallback_json.contains("\"refreshHz\":60"),
        "Active refresh_hz must serialize as camelCase refreshHz: {vd_fallback_json}"
    );
    assert_eq!(
        serde_json::from_str::<VirtualDisplayReply>(&vd_fallback_json).unwrap(),
        vd_fallback
    );

    // Legacy 6-element CBOR array (without n(6)) decodes to refresh_hz: None.
    let mut legacy_cbor = Vec::new();
    {
        let mut enc = minicbor::Encoder::new(&mut legacy_cbor);
        enc.array(6)
            .unwrap()
            .u32(2)
            .unwrap()
            .u8(1)
            .unwrap()
            .u32(2360)
            .unwrap()
            .u32(1640)
            .unwrap()
            .bool(true)
            .unwrap()
            .null()
            .unwrap();
    }
    let decoded_legacy_cbor: VirtualDisplayReply = minicbor::decode(&legacy_cbor).unwrap();
    assert_eq!(decoded_legacy_cbor.state, VirtualDisplayState::Active);
    assert_eq!(decoded_legacy_cbor.display_index, Some(1));
    assert_eq!(decoded_legacy_cbor.refresh_hz, None);

    // 2. Terminal small keystroke on Control, large paste & output on Bulk
    let fast_key = ControllerMsg::Term(Some(TermCtrlMsg::Input {
        term_id: 1,
        data: b"ls -la\n".to_vec(),
    }));
    assert_eq!(fast_key.lane(), SessionLane::Control);
    let big_paste = ControllerMsg::Term(Some(TermCtrlMsg::Input {
        term_id: 1,
        data: vec![b'x'; 8192],
    }));
    assert_eq!(big_paste.lane(), SessionLane::Bulk);
    let term_out = HostMsg::Term(Some(TermHostMsg::Output {
        term_id: 1,
        data: b"\x1b[32mok\x1b[0m\r\n".to_vec(),
    }));
    assert_eq!(term_out.lane(), SessionLane::Bulk);
    assert!(matches!(
        framing::decode_known::<HostMsg>(&framing::to_vec(&term_out)).unwrap(),
        HostMsg::Term(Some(TermHostMsg::Output { term_id: 1, .. }))
    ));

    // TermCtrlMsg::Open / TermHostMsg::Opened 新增可选 shell 与 admin 字段向后兼容测试
    let open_admin = ControllerMsg::Term(Some(TermCtrlMsg::Open {
        term_id: 2,
        cols: 120,
        rows: 32,
        cwd: None,
        shell: Some("pwsh".into()),
        admin: true,
    }));
    assert_eq!(open_admin.lane(), SessionLane::Control);
    assert!(matches!(
        framing::decode_known::<ControllerMsg>(&framing::to_vec(&open_admin)).unwrap(),
        ControllerMsg::Term(Some(TermCtrlMsg::Open {
            term_id: 2,
            shell: Some(ref sh),
            admin: true,
            ..
        })) if sh == "pwsh"
    ));
    let opened_admin = HostMsg::Term(Some(TermHostMsg::Opened {
        term_id: 2,
        ok: true,
        shell: "pwsh.exe".into(),
        detail: None,
        admin: true,
    }));
    assert!(matches!(
        framing::decode_known::<HostMsg>(&framing::to_vec(&opened_admin)).unwrap(),
        HostMsg::Term(Some(TermHostMsg::Opened {
            term_id: 2,
            ok: true,
            admin: true,
            ..
        }))
    ));

    // 3. Tunnel Open/Credit on Control; Data/Eof/Close ordered together on Bulk
    let tun_open = ControllerMsg::Tunnel(Some(TunnelCtrlMsg::Open {
        conn_id: 9,
        target_host: "127.0.0.1".into(),
        target_port: 3000,
    }));
    assert_eq!(tun_open.lane(), SessionLane::Control);
    let tun_eof = ControllerMsg::Tunnel(Some(TunnelCtrlMsg::Eof { conn_id: 9 }));
    assert_eq!(tun_eof.lane(), SessionLane::Bulk);
    let tun_data = HostMsg::Tunnel(Some(TunnelHostMsg::Data {
        conn_id: 9,
        data: b"HTTP/1.1 200 OK\r\n\r\n".to_vec(),
    }));
    assert_eq!(tun_data.lane(), SessionLane::Bulk);
    let tun_host_close = HostMsg::Tunnel(Some(TunnelHostMsg::Close {
        conn_id: 9,
        detail: None,
    }));
    assert_eq!(tun_host_close.lane(), SessionLane::Bulk);

    // 4. File manager request/response roundtrip
    let fs_list = ControllerMsg::Fs(Some(FsCtrlMsg::ListDir {
        req_id: 42,
        path: "/Users/wujie".into(),
    }));
    assert_eq!(fs_list.lane(), SessionLane::Control);
    let fs_dir = HostMsg::Fs(Some(FsHostMsg::Dir {
        req_id: 42,
        path: "/Users/wujie".into(),
        parent: Some("/Users".into()),
        items: vec![FsItem {
            name: "Work".into(),
            path: "/Users/wujie/Work".into(),
            is_dir: true,
            is_symlink: false,
            size: 0,
            mtime_ms: Some(1_700_000_000_000),
        }],
        error: None,
    }));
    assert_eq!(fs_dir.lane(), SessionLane::Bulk);
    assert!(matches!(
        framing::decode_known::<HostMsg>(&framing::to_vec(&fs_dir)).unwrap(),
        HostMsg::Fs(Some(FsHostMsg::Dir { req_id: 42, .. }))
    ));
}

#[test]
fn paused_video_is_a_trailing_extension_of_the_old_quality_settings() {
    // 与旧被控端一样只解前七项，不能把暂停误读成画光标或 4:4:4，也不能影响握手里的下一项。
    #[derive(Decode)]
    struct Legacy {
        #[n(0)]
        fps: u8,
        #[n(1)]
        bitrate: u32,
        #[cbor(n(5), default)]
        draw_cursor: bool,
        #[cbor(n(6), default)]
        chroma_444: bool,
    }
    for draw_cursor in [false, true] {
        for chroma_444 in [false, true] {
            let paused = QualitySettings {
                fps: 5,
                bitrate_kbps: 417,
                draw_cursor,
                chroma_444,
                video_paused: true,
                ..Default::default()
            };
            let wire = framing::to_vec(&(paused, true));
            let (old, audio): (Legacy, bool) = framing::decode_known(&wire).unwrap();
            assert_eq!(
                (old.fps, old.bitrate, old.draw_cursor, old.chroma_444, audio),
                (5, 417, draw_cursor, chroma_444, true)
            );
            let (new, _): (QualitySettings, bool) = framing::decode_known(&wire).unwrap();
            assert_eq!(new.sanitized(), paused);
        }
    }
}

#[test]
fn application_session_messages_roundtrip() {
    use airhand_proto::session::{AppWindow, ApplicationState};
    // v0.5.10 encoded tag 31 with a single window ID and tag 28 with three fields.
    let old_request = [0x82, 0x18, 31, 0x81, 7];
    assert!(matches!(
        framing::decode_known::<ControllerMsg>(&old_request).unwrap(),
        ControllerMsg::Application { id: Some(7), dedicated: None }
    ));
    let old_list = [0x82, 0x18, 28, 0x83, 0, 0x80, 0];
    assert!(matches!(
        framing::decode_known::<HostMsg>(&old_list).unwrap(),
        HostMsg::Applications { supports_dedicated: None, .. }
    ));
    for expected_id in [None, Some(7)] {
        let dedicated = expected_id.map(|_| true);
        let msg = ControllerMsg::Application { id: expected_id, dedicated };
        assert_eq!(msg.lane(), SessionLane::Control);
        let wire = framing::to_vec(&msg);
        match framing::decode_known::<ControllerMsg>(&wire).unwrap() {
            ControllerMsg::Application { id, dedicated: got } => assert_eq!((id, got), (expected_id, dedicated)),
            other => panic!("unexpected: {other:?}"),
        }
    }
    let host_msg = HostMsg::Applications {
        supports_dedicated: Some(true),
        state: ApplicationState::Active,
        windows: vec![AppWindow {
            id: 7,
            title: "Test".into(),
            width: 800,
            height: 600,
            scale_percent: Some(200),
            first_seq: Some(12),
        }],
        first_seq: 12,
    };
    assert_eq!(host_msg.lane(), SessionLane::Control);
    let wire = framing::to_vec(&host_msg);
    match framing::decode_known::<HostMsg>(&wire).unwrap() {
        HostMsg::Applications {
            state,
            windows,
            first_seq,
            supports_dedicated,
        } => {
            assert_eq!(supports_dedicated, Some(true));
            assert_eq!(state, ApplicationState::Active);
            assert_eq!(first_seq, 12);
            assert_eq!(windows.len(), 1);
            assert_eq!(windows[0].title, "Test");
            assert_eq!(windows[0].scale_percent, Some(200));
            assert_eq!(windows[0].first_seq, Some(12));
        }
        other => panic!("unexpected: {other:?}"),
    }

    let close_child = ControllerMsg::CloseApplicationWindow { id: 109 };
    assert_eq!(close_child.lane(), SessionLane::Control);
    let close_wire = framing::to_vec(&close_child);
    match framing::decode_known::<ControllerMsg>(&close_wire).unwrap() {
        ControllerMsg::CloseApplicationWindow { id } => assert_eq!(id, 109),
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn app_window_scale_percent_and_first_seq_forward_and_backward_wire_compat() {
    use airhand_proto::session::{AppWindow, ApplicationState};

    #[derive(minicbor::Encode, minicbor::Decode, Debug, PartialEq, Eq)]
    struct LegacyAppWindow4 {
        #[n(0)]
        id: u32,
        #[n(1)]
        title: String,
        #[n(2)]
        width: u32,
        #[n(3)]
        height: u32,
    }

    #[derive(minicbor::Encode, minicbor::Decode, Debug, PartialEq, Eq)]
    struct LegacyAppWindow5 {
        #[n(0)]
        id: u32,
        #[n(1)]
        title: String,
        #[n(2)]
        width: u32,
        #[n(3)]
        height: u32,
        #[n(4)]
        scale_percent: Option<u16>,
    }

    // 1. Legacy 4-element 0.5.20 AppWindow CBOR decodes cleanly with scale_percent == None, first_seq == None.
    let legacy = LegacyAppWindow4 {
        id: 42,
        title: "微信".into(),
        width: 1800,
        height: 1240,
    };
    let legacy_cbor = minicbor::to_vec(&legacy).unwrap();
    assert_eq!(legacy_cbor[0], 0x84, "legacy AppWindow must be a 4-element CBOR array");
    let decoded_from_legacy: AppWindow = minicbor::decode(&legacy_cbor).unwrap();
    assert_eq!(
        decoded_from_legacy,
        AppWindow {
            id: 42,
            title: "微信".into(),
            width: 1800,
            height: 1240,
            scale_percent: None,
            first_seq: None,
        }
    );
    let legacy_json = serde_json::to_value(&decoded_from_legacy).unwrap();
    assert_eq!(legacy_json.get("scale_percent"), None);
    assert_eq!(legacy_json.get("first_seq"), None);

    // 2. 5-element 0.5.21 AppWindow (first_seq == None) keeps exact 0x85 array layout and round-trips.
    let v0521 = AppWindow {
        id: 42,
        title: "微信".into(),
        width: 1800,
        height: 1240,
        scale_percent: Some(200),
        first_seq: None,
    };
    let v0521_cbor = minicbor::to_vec(&v0521).unwrap();
    assert_eq!(v0521_cbor[0], 0x85, "AppWindow without first_seq must remain a 5-element CBOR array");
    let roundtrip_5: AppWindow = minicbor::decode(&v0521_cbor).unwrap();
    assert_eq!(roundtrip_5, v0521);
    let decoded_into_legacy4: LegacyAppWindow4 = minicbor::decode(&v0521_cbor).unwrap();
    assert_eq!(decoded_into_legacy4, legacy);

    // 3. Multi-window 6-element AppWindow (first_seq == Some) round-trips AND decodes cleanly into 4-field & 5-field decoders.
    let multiwin_child = AppWindow {
        id: 108,
        title: "微信 — 预览".into(),
        width: 1240,
        height: 1646,
        scale_percent: Some(200),
        first_seq: Some(37),
    };
    let child_cbor = minicbor::to_vec(&multiwin_child).unwrap();
    assert_eq!(child_cbor[0], 0x86, "AppWindow with first_seq must encode as a 6-element CBOR array");
    let roundtrip_6: AppWindow = minicbor::decode(&child_cbor).unwrap();
    assert_eq!(roundtrip_6, multiwin_child);
    let into_5: LegacyAppWindow5 = minicbor::decode(&child_cbor).unwrap();
    assert_eq!(
        into_5,
        LegacyAppWindow5 {
            id: 108,
            title: "微信 — 预览".into(),
            width: 1240,
            height: 1646,
            scale_percent: Some(200),
        }
    );
    let into_4: LegacyAppWindow4 = minicbor::decode(&child_cbor).unwrap();
    assert_eq!(into_4.id, 108);
    let child_json = serde_json::to_value(&multiwin_child).unwrap();
    assert_eq!(child_json["scale_percent"], serde_json::json!(200));
    assert_eq!(child_json["first_seq"], serde_json::json!(37));

    // 4. HostMsg::Applications containing legacy 4-element AppWindow bytes decodes cleanly.
    let mut legacy_host_msg = vec![0x82, 0x18, 28, 0x84, 3, 0x81];
    legacy_host_msg.extend_from_slice(&legacy_cbor);
    legacy_host_msg.extend_from_slice(&[9, 0xf5]); // first_seq = 9, supports_dedicated = true
    match framing::decode_known::<HostMsg>(&legacy_host_msg).unwrap() {
        HostMsg::Applications {
            state,
            windows,
            first_seq,
            supports_dedicated,
        } => {
            assert_eq!(state, ApplicationState::Active);
            assert_eq!(first_seq, 9);
            assert_eq!(supports_dedicated, Some(true));
            assert_eq!(windows.len(), 1);
            assert_eq!(windows[0].scale_percent, None);
            assert_eq!(windows[0].first_seq, None);
        }
        other => panic!("unexpected: {other:?}"),
    }

    // 5. Legacy controller decoder safely reports Unknown(36) for CloseApplicationWindow.
    #[derive(minicbor::Encode, minicbor::Decode, Debug)]
    enum LegacyControllerMsg35 {
        #[n(35)]
        SetupMicDriver,
    }
    let close_bytes = framing::to_vec(&ControllerMsg::CloseApplicationWindow { id: 108 });
    assert!(matches!(
        framing::decode::<LegacyControllerMsg35>(&close_bytes).unwrap(),
        framing::Decoded::Unknown(36)
    ));
}

#[test]
fn mcp_v4_delta_screenshot_interrupt_annotate_and_ui_tree_compat() {
    use airhand_proto::session::{
        AnnotationItem, AnnotationKind, AnnotationRequest, CropRect, ImageFormat,
        McpInterruptReason, ScreenshotReply, ScreenshotRequest, UiNode, UiTreeReply, UiTreeRequest,
    };

    // 0.4.17 legacy 7-element ScreenshotRequest wire compatibility
    #[derive(minicbor::Encode, minicbor::Decode, Debug, PartialEq, Eq)]
    struct LegacyShotReq {
        #[n(0)]
        req_id: u32,
        #[n(1)]
        display: Option<u8>,
        #[n(2)]
        crop: Option<CropRect>,
        #[n(3)]
        max_long: u16,
        #[n(4)]
        format: ImageFormat,
        #[n(5)]
        quality: u8,
        #[n(6)]
        draw_cursor: bool,
    }
    let old_req = LegacyShotReq {
        req_id: 42,
        display: Some(0),
        crop: None,
        max_long: 1568,
        format: ImageFormat::Jpeg,
        quality: 84,
        draw_cursor: false,
    };
    let old_bytes = minicbor::to_vec(&old_req).unwrap();
    let new_req: ScreenshotRequest = minicbor::decode(&old_bytes).unwrap();
    assert_eq!(new_req.req_id, 42);
    assert!(!new_req.diff_only);
    assert_eq!(new_req.wait_change_ms, 0);
    assert_eq!(new_req.baseline_only, 0);
    // Default trailing fields must encode identically to 0.4.17 wire bytes
    assert_eq!(minicbor::to_vec(&new_req).unwrap(), old_bytes);

    // 0.4.18 -> 0.4.17 forward compat for ScreenshotReply
    #[derive(minicbor::Encode, minicbor::Decode, Debug, PartialEq, Eq)]
    struct LegacyShotRep {
        #[n(0)]
        req_id: u32,
        #[n(1)]
        display: u8,
        #[n(2)]
        display_width: u32,
        #[n(3)]
        display_height: u32,
        #[n(4)]
        crop: CropRect,
        #[n(5)]
        image_width: u32,
        #[n(6)]
        image_height: u32,
        #[n(7)]
        mime: String,
        #[cbor(n(8), with = "minicbor::bytes")]
        data: Vec<u8>,
        #[n(9)]
        error: Option<String>,
    }
    let v4_rep = ScreenshotReply {
        req_id: 42,
        display: 0,
        display_width: 1920,
        display_height: 1080,
        crop: CropRect { x: 10, y: 20, width: 200, height: 100 },
        image_width: 200,
        image_height: 100,
        mime: "image/png".into(),
        data: vec![1, 2, 3],
        error: None,
        changed: Some(true),
        diff_ratio_pct: Some(5),
    };
    let v4_bytes = minicbor::to_vec(&v4_rep).unwrap();
    let old_rep: LegacyShotRep = minicbor::decode(&v4_bytes).unwrap();
    assert_eq!(old_rep.req_id, 42);
    assert_eq!(old_rep.data, vec![1, 2, 3]);

    // SetMcpSession backward compat (1-field old -> 2-field new)
    let set_old_wire = framing::to_vec(&ControllerMsg::SetMcpSession {
        read_only: true,
        clear_emergency: false,
    });
    match framing::decode_known::<ControllerMsg>(&set_old_wire).unwrap() {
        ControllerMsg::SetMcpSession {
            read_only,
            clear_emergency,
        } => {
            assert!(read_only);
            assert!(!clear_emergency);
        }
        other => panic!("unexpected: {other:?}"),
    }

    // Lane routing and roundtrip for new v4 messages
    let intr = HostMsg::McpInterrupt {
        reason: McpInterruptReason::DoubleEsc,
        seq: 7,
        read_only_engaged: true,
    };
    assert_eq!(intr.lane(), SessionLane::Control);
    let intr_wire = framing::to_vec(&intr);
    match framing::decode_known::<HostMsg>(&intr_wire).unwrap() {
        HostMsg::McpInterrupt {
            reason,
            seq,
            read_only_engaged,
        } => {
            assert_eq!(reason, McpInterruptReason::DoubleEsc);
            assert_eq!(seq, 7);
            assert!(read_only_engaged);
        }
        other => panic!("unexpected: {other:?}"),
    }

    let ann = ControllerMsg::Annotate(AnnotationRequest {
        req_id: 5,
        display: 0,
        clear: true,
        ttl_ms: 4000,
        items: vec![AnnotationItem {
            kind: AnnotationKind::Circle,
            x: 0.5,
            y: 0.5,
            x2: 0.05,
            y2: 0.05,
            label: Some("Click here".into()),
            color: Some("red".into()),
        }],
    });
    assert_eq!(ann.lane(), SessionLane::Control);
    assert!(matches!(
        framing::decode_known::<ControllerMsg>(&framing::to_vec(&ann)).unwrap(),
        ControllerMsg::Annotate(_)
    ));

    let ann_res = HostMsg::AnnotateResult {
        req_id: 5,
        ok: true,
        detail: None,
    };
    assert_eq!(ann_res.lane(), SessionLane::Control);

    let ui_req = ControllerMsg::QueryUiTree(UiTreeRequest {
        req_id: 9,
        hwnd: None,
        max_nodes: 80,
        max_depth: 6,
        interactive_only: true,
        query: Some("Save".into()),
    });
    assert_eq!(ui_req.lane(), SessionLane::Control);

    let ui_rep = HostMsg::UiTree(UiTreeReply {
        req_id: 9,
        window_title: "Notes".into(),
        process_name: "Notes".into(),
        window_hwnd: 123,
        display: 0,
        display_width: 2940,
        display_height: 1912,
        nodes: vec![UiNode {
            id: 1,
            parent_id: None,
            role: "button".into(),
            name: "Save".into(),
            value: None,
            x: 100,
            y: 200,
            width: 80,
            height: 32,
            enabled: true,
            focused: false,
            selected: false,
        }],
        truncated: false,
        error: None,
    });
    assert_eq!(ui_rep.lane(), SessionLane::Bulk);
    match framing::decode_known::<HostMsg>(&framing::to_vec(&ui_rep)).unwrap() {
        HostMsg::UiTree(r) => {
            assert_eq!(r.req_id, 9);
            assert_eq!(r.nodes.len(), 1);
            assert_eq!(r.nodes[0].role, "button");
        }
        other => panic!("unexpected: {other:?}"),
    }

    let clip_sync = ControllerMsg::ClipSyncBegin { seq: 42 };
    assert_eq!(clip_sync.lane(), SessionLane::Control);
    match framing::decode_known::<ControllerMsg>(&framing::to_vec(&clip_sync)).unwrap() {
        ControllerMsg::ClipSyncBegin { seq } => assert_eq!(seq, 42),
        other => panic!("unexpected ClipSyncBegin decode: {other:?}"),
    }

    // Phase 3: InputEvent::Stylus CBOR round-trip & HostHello::stylus backward compat
    let stylus_ev = ControllerMsg::Input {
        t: 77,
        events: vec![InputEvent::Stylus {
            x: 0.25,
            y: 0.75,
            pressure: 0.625,
            tilt_x: -15,
            tilt_y: 22,
            twist: 180,
            phase: StylusPhase::Move,
            eraser: false,
            pointer_id: 9,
            stream: 1,
        }],
    };
    assert_eq!(stylus_ev.lane(), SessionLane::Control);
    match framing::decode_known::<ControllerMsg>(&framing::to_vec(&stylus_ev)).unwrap() {
        ControllerMsg::Input { t: 77, events } => {
            assert_eq!(events.len(), 1);
            assert!(events[0].understood());
            assert!(matches!(
                events[0],
                InputEvent::Stylus {
                    phase: StylusPhase::Move,
                    tilt_x: -15,
                    tilt_y: 22,
                    twist: 180,
                    eraser: false,
                    pointer_id: 9,
                    stream: 1,
                    ..
                }
            ));
        }
        other => panic!("unexpected Stylus decode: {other:?}"),
    }

    let mut batch = vec![
        InputEvent::Stylus {
            x: 0.1,
            y: 0.1,
            pressure: 0.0,
            tilt_x: 0,
            tilt_y: 0,
            twist: 0,
            phase: StylusPhase::Hover,
            eraser: false,
            pointer_id: 1,
            stream: 0,
        },
        InputEvent::Stylus {
            x: 0.2,
            y: 0.2,
            pressure: 0.0,
            tilt_x: 0,
            tilt_y: 0,
            twist: 0,
            phase: StylusPhase::Hover,
            eraser: false,
            pointer_id: 1,
            stream: 0,
        },
        InputEvent::Stylus {
            x: 0.2,
            y: 0.2,
            pressure: 0.5,
            tilt_x: 0,
            tilt_y: 0,
            twist: 0,
            phase: StylusPhase::Down,
            eraser: false,
            pointer_id: 1,
            stream: 0,
        },
        InputEvent::Stylus {
            x: 0.3,
            y: 0.3,
            pressure: 0.6,
            tilt_x: 0,
            tilt_y: 0,
            twist: 0,
            phase: StylusPhase::Move,
            eraser: false,
            pointer_id: 1,
            stream: 0,
        },
        InputEvent::Stylus {
            x: 0.4,
            y: 0.4,
            pressure: 0.7,
            tilt_x: 0,
            tilt_y: 0,
            twist: 0,
            phase: StylusPhase::Move,
            eraser: false,
            pointer_id: 1,
            stream: 0,
        },
        InputEvent::Stylus {
            x: 0.4,
            y: 0.4,
            pressure: 0.0,
            tilt_x: 0,
            tilt_y: 0,
            twist: 0,
            phase: StylusPhase::Up,
            eraser: false,
            pointer_id: 1,
            stream: 0,
        },
    ];
    InputEvent::coalesce(&mut batch);
    assert_eq!(batch.len(), 5);
    assert!(matches!(batch[0], InputEvent::Stylus { x, phase: StylusPhase::Hover, .. } if (x - 0.2).abs() < 1e-6));
    assert!(matches!(batch[1], InputEvent::Stylus { phase: StylusPhase::Down, .. }));
    assert!(matches!(batch[2], InputEvent::Stylus { x, phase: StylusPhase::Move, .. } if (x - 0.3).abs() < 1e-6));
    assert!(matches!(batch[3], InputEvent::Stylus { x, phase: StylusPhase::Move, .. } if (x - 0.4).abs() < 1e-6));
    assert!(matches!(batch[4], InputEvent::Stylus { phase: StylusPhase::Up, .. }));
}

#[test]
fn cursor_pos_wire_compat_with_v051_peers() {
    use airhand_proto::handshake::SessionMode;
    use airhand_proto::minicbor::{Decode, Encode};

    // Exact v0.5.1 wire layouts (without `cursor_pos` trailing field / variant 2)
    #[derive(Encode, Decode, Debug, PartialEq)]
    struct V051ControllerIntro {
        #[n(0)]
        version: u16,
        #[n(1)]
        name: String,
        #[n(2)]
        os: String,
        #[n(3)]
        settings: QualitySettings,
        #[n(4)]
        audio: bool,
        #[n(5)]
        view: Vec<StreamView>,
        #[cbor(n(6), default)]
        mode: SessionMode,
    }

    #[derive(Encode, Decode, Debug, PartialEq)]
    enum V051HostDatagram {
        #[n(0)]
        Pong {
            #[n(0)]
            t: u64,
        },
        #[n(1)]
        Probe {
            #[n(0)]
            t: u64,
        },
    }

    // 1. New v0.5.2 ControllerIntro with cursor_pos=true (both Desktop & Application modes)
    //    must decode cleanly on an old v0.5.1 host without error!
    for mode in [SessionMode::Desktop, SessionMode::Application] {
        let new_intro = ControllerIntro {
            version: SESSION_VERSION,
            name: "iPad".into(),
            os: "iPadOS".into(),
            settings: QualitySettings::default(),
            audio: false,
            view: vec![],
            mode,
            cursor_pos: true,
        };
        let bytes = framing::to_vec(&new_intro);
        let decoded_new: ControllerIntro = framing::decode_known(&bytes).unwrap();
        assert_eq!(decoded_new, new_intro);

        let decoded_old: V051ControllerIntro = framing::decode_known(&bytes).unwrap();
        assert_eq!(decoded_old.name, "iPad");
        assert_eq!(decoded_old.mode, mode);
    }

    // 2. Old v0.5.1 ControllerIntro decodes on new v0.5.2 host with cursor_pos == false
    let old_bytes = framing::to_vec(&V051ControllerIntro {
        version: SESSION_VERSION,
        name: "OldWin".into(),
        os: "Windows".into(),
        settings: QualitySettings::default(),
        audio: true,
        view: vec![],
        mode: SessionMode::Desktop,
    });
    let decoded_from_old: ControllerIntro = framing::decode_known(&old_bytes).unwrap();
    assert!(!decoded_from_old.cursor_pos);

    // 3. HostDatagram::CursorPos roundtrip + safe Unknown(2) on old v0.5.1 decoder
    let dg = HostDatagram::CursorPos {
        display: 1,
        x: 32768,
        y: 65535,
        inside: true,
    };
    let dg_bytes = framing::to_vec(&dg);
    let back: HostDatagram = framing::decode_known(&dg_bytes).unwrap();
    assert_eq!(back, dg);
    assert!(matches!(
        framing::decode::<V051HostDatagram>(&dg_bytes).unwrap(),
        framing::Decoded::Unknown(2)
    ));
}

#[test]
fn mouse_move_window_id_v10_backward_and_forward_compatible() {
    #[derive(Encode, Decode, Debug, PartialEq)]
    enum LegacyInputEvent {
        #[n(0)]
        MouseMove {
            #[n(0)]
            x: f32,
            #[n(1)]
            y: f32,
            #[cbor(n(2), default)]
            stream: u8,
        },
    }

    // 1. New MouseMove with window_id: None encodes identically to legacy v10 golden bytes
    let untagged = InputEvent::MouseMove {
        x: 0.5,
        y: 0.25,
        stream: 1,
        window_id: None,
    };
    let untagged_bytes = framing::to_vec(&untagged);
    let legacy_decoded: LegacyInputEvent = framing::decode_known(&untagged_bytes).unwrap();
    assert_eq!(
        legacy_decoded,
        LegacyInputEvent::MouseMove {
            x: 0.5,
            y: 0.25,
            stream: 1,
        }
    );

    // 2. New MouseMove with window_id: Some(42) roundtrips on new peers and decodes cleanly on legacy peers
    let tagged = InputEvent::MouseMove {
        x: 0.5,
        y: 0.25,
        stream: 2,
        window_id: Some(42),
    };
    let tagged_bytes = framing::to_vec(&tagged);
    let roundtrip: InputEvent = framing::decode_known(&tagged_bytes).unwrap();
    assert_eq!(roundtrip, tagged);
    let legacy_from_tagged: LegacyInputEvent = framing::decode_known(&tagged_bytes).unwrap();
    assert_eq!(
        legacy_from_tagged,
        LegacyInputEvent::MouseMove {
            x: 0.5,
            y: 0.25,
            stream: 2,
        }
    );

    // 3. Legacy 3-field CBOR MouseMove decodes with window_id == None on new peers
    let legacy_bytes = framing::to_vec(&LegacyInputEvent::MouseMove {
        x: 0.75,
        y: 0.125,
        stream: 1,
    });
    let decoded_new: InputEvent = framing::decode_known(&legacy_bytes).unwrap();
    assert_eq!(
        decoded_new,
        InputEvent::MouseMove {
            x: 0.75,
            y: 0.125,
            stream: 1,
            window_id: None,
        }
    );
}

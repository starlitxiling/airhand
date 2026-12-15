//! MCP 工具列表定义（JSON Schema）。

use serde_json::{Value, json};

pub fn tool_definitions() -> Value {
    let mut defs = Vec::new();
    if let Value::Array(mut a) = json!([
        {
            "name": "airhand_list_devices",
            "description": "List paired/saved remote computers plus this local computer itself (`is_local_self: true`, connectable via `\"self\"`, `\"local\"`, or its 6-digit code), including alias, hostname, OS, Wake-on-LAN MAC, local unlock credential status, and active MCP session status.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "airhand_wake",
            "description": "Wake a powered-off or sleeping remote computer via local LAN magic packets plus cross-subnet WakeRelay peers, and optionally wait until the host comes online on the Airhand relay server.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device": {
                        "type": "string",
                        "description": "Device alias, hostname, or 6-digit control code from airhand_list_devices."
                    },
                    "wait_online_sec": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 180,
                        "default": 90,
                        "description": "Seconds to wait for the remote host to come online (0 to return immediately after sending WoL)."
                    }
                },
                "required": ["device"],
                "additionalProperties": false
            }
        },
        {
            "name": "airhand_connect",
            "description": "Connect passwordlessly to a paired remote computer OR this local computer itself (`device: \"self\"`, `\"local\"`, or its own 6-digit code — useful when the local OS screen is locked or requires privacy-curtain control). Presence-aware by default on 0.3.9+ hosts: auto-enables privacy curtain and speaker mute ONLY when the target computer is locked or unattended (>=120s idle with 0 human controllers), and stays non-intrusive (privacy=false, mute_host=false) when a human is actively using it or when read_only=true.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device": {
                        "type": "string",
                        "description": "Device alias, hostname, 6-digit control code, or `\"self\"` / `\"local\"` for this computer itself."
                    },
                    "read_only": {
                        "type": "boolean",
                        "default": false,
                        "description": "Pure observation mode: permits screenshots, window listing, status, and clipboard reads, while blocking all mouse/keyboard actions, window focus, clipboard writes, unlock, and privacy/power mutations."
                    },
                    "privacy": {
                        "type": "boolean",
                        "description": "Override remote privacy black curtain (when omitted, auto-enables only on unattended/locked hosts and stays false when a human is active or read_only=true)."
                    },
                    "mute_host": {
                        "type": "boolean",
                        "description": "Override physical speaker mute on the remote host (when omitted, follows presence-aware privacy behavior)."
                    },
                    "auto_unlock": {
                        "type": "boolean",
                        "default": false,
                        "description": "If true and the remote OS is locked, automatically unlock using the local Keychain credential."
                    },
                    "lock_on_disconnect": {
                        "type": "boolean",
                        "description": "Automatically lock the remote OS if the session disconnects."
                    }
                },
                "required": ["device"],
                "additionalProperties": false
            }
        },
        {
            "name": "airhand_disconnect",
            "description": "Disconnect an active Airhand MCP session, optionally locking the remote computer first.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "integer",
                        "description": "Session ID to disconnect (optional when only one session is active)."
                    },
                    "lock": {
                        "type": "boolean",
                        "default": false,
                        "description": "Lock the remote OS screen right before disconnecting."
                    },
                    "all": {
                        "type": "boolean",
                        "default": false,
                        "description": "Disconnect all active MCP sessions."
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "airhand_status",
            "description": "Query live session health, display geometry, privacy/mute state, and remote OS desktop lock/CapsLock/tray status.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "integer",
                        "description": "Session ID (optional when only one session is active)."
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "airhand_unlock",
            "description": "Unlock the remote Windows/macOS lock screen using the credential stored in local OS Keychain (`airhand mcp set-unlock <device>`). Never exposes the credential to the model and enforces a 1-strike circuit breaker against OS account lockout.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "integer",
                        "description": "Session ID (optional when only one session is active)."
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "airhand_screenshot",
            "description": "Capture an on-demand crisp screenshot of the remote display (or a cropped region) and return the image along with an observation_id required for coordinate-based actions.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "integer",
                        "description": "Session ID (optional when only one session is active)."
                    },
                    "display": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Target display index (defaults to current primary/selected display)."
                    },
                    "crop": {
                        "type": "object",
                        "description": "Optional crop rectangle in physical display pixels (e.g. a chat window region for lossless text inspection).",
                        "properties": {
                            "x": { "type": "integer", "minimum": 0 },
                            "y": { "type": "integer", "minimum": 0 },
                            "width": { "type": "integer", "minimum": 1 },
                            "height": { "type": "integer", "minimum": 1 }
                        },
                        "required": ["x", "y", "width", "height"],
                        "additionalProperties": false
                    },
                    "max_long": {
                        "type": "integer",
                        "minimum": 256,
                        "maximum": 3840,
                        "default": 1568,
                        "description": "Maximum long-edge resolution in pixels."
                    },
                    "format": {
                        "type": "string",
                        "enum": ["jpeg", "png"],
                        "description": "Image format (defaults to png when crop is provided, otherwise jpeg)."
                    },
                    "quality": {
                        "type": "integer",
                        "minimum": 35,
                        "maximum": 95,
                        "default": 84,
                        "description": "JPEG quality (35-95)."
                    },
                    "draw_cursor": {
                        "type": "boolean",
                        "default": false,
                        "description": "Composite the remote mouse cursor onto the screenshot."
                    }
                },
                "additionalProperties": false
            }
        }
    ]) {
        defs.append(&mut a);
    }
    if let Value::Array(mut b) = json!([
        {
            "name": "airhand_action",
            "description": "Execute a single GUI input step or a sequence of up to 12 steps (click, double_click, right_click, middle_click, move, drag, scroll, type_text, key_press, hotkey, wait_ms, wait_change). Targets can use pixel coordinates `(x, y)` with `observation_id` from `airhand_screenshot`, OR semantic `element_ref` (e.g. `el_1_12`) from `airhand_ui_tree`. Pass `return_frame: \"changed\"` for fast delta-cropped visual feedback (returns only the changed region or `{changed: false}` without wasting image tokens). Automatically aborts immediately if a human physically moves the mouse/types or double-presses Esc.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "integer",
                        "description": "Session ID (optional when only one session is active)."
                    },
                    "observation_id": {
                        "type": "string",
                        "description": "observation_id from the screenshot whose pixel coordinates (x, y) are referenced."
                    },
                    "element_ref": {
                        "type": "string",
                        "description": "Semantic UI element reference (e.g. `el_1_12`) from `airhand_ui_tree`. Can be used instead of `(x, y)` + `observation_id` for click, double_click, right_click, middle_click, move, scroll, or type_text (clicks to focus then types)."
                    },
                    "action": {
                        "type": "string",
                        "enum": [
                            "click",
                            "double_click",
                            "right_click",
                            "middle_click",
                            "move",
                            "drag",
                            "scroll",
                            "type_text",
                            "key_press",
                            "hotkey",
                            "wait_ms",
                            "wait_change"
                        ],
                        "description": "Single action type (omit if passing `sequence`)."
                    },
                    "x": { "type": "number", "description": "Pixel X in the referenced screenshot [0..image_width)." },
                    "y": { "type": "number", "description": "Pixel Y in the referenced screenshot [0..image_height)." },
                    "to_x": { "type": "number", "description": "Drag destination pixel X." },
                    "to_y": { "type": "number", "description": "Drag destination pixel Y." },
                    "clicks_x": { "type": "number", "description": "Horizontal scroll notches (positive = right)." },
                    "clicks_y": { "type": "number", "description": "Vertical scroll notches (negative = scroll down, positive = scroll up; 1 notch = 120 wheel units)." },
                    "dx": { "type": "integer", "description": "Raw horizontal wheel delta (120 = 1 notch)." },
                    "dy": { "type": "integer", "description": "Raw vertical wheel delta (-120 = 1 notch down)." },
                    "text": { "type": "string", "description": "Single-line Unicode text to enter (no CR/LF; defaults to clipboard + humanized Ctrl+V / Cmd+V so zero VK_PACKET is emitted and IME never intercepts characters)." },
                    "typing_mode": {
                        "type": "string",
                        "enum": ["auto", "paste", "scancode"],
                        "default": "auto",
                        "description": "Text entry mode: 'auto'/'paste' uses clipboard + humanized physical Ctrl+V/Cmd+V (safe for WeChat/QQ and CJK IMEs); 'scancode' types ASCII keys one-by-one with natural hold/flight jitter."
                    },
                    "key": { "type": "string", "description": "Key name for key_press (e.g. Enter, Escape, Tab, Backspace, KeyA, F5)." },
                    "keys": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Modifier+key chord for hotkey (e.g. [\"Ctrl\", \"F\"], [\"Ctrl\", \"V\"], [\"Shift\", \"Enter\"])."
                    },
                    "ms": { "type": "integer", "minimum": 0, "maximum": 10000, "description": "Delay in milliseconds for wait_ms." },
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": 100,
                        "maximum": 10000,
                        "default": 3000,
                        "description": "Maximum milliseconds to wait for screen pixels to change in `wait_change`."
                    },
                    "sequence": {
                        "type": "array",
                        "maxItems": 12,
                        "description": "Batch of up to 12 ordered steps; each item accepts action, observation_id, element_ref, x, y, to_x, to_y, clicks_x, clicks_y, dx, dy, text, typing_mode, key, keys, ms, timeout_ms.",
                        "items": { "type": "object" }
                    },
                    "return_frame": {
                        "type": "string",
                        "enum": ["changed", "full", "none"],
                        "description": "Post-action visual feedback mode: `changed` returns a cropped delta image of only the changed region (or text-only `{changed: false}` if unchanged); `full` returns a full-display screenshot; `none` skips the screenshot. Overrides `observe_after` when specified."
                    },
                    "observe_after": {
                        "type": "boolean",
                        "default": true,
                        "description": "Legacy boolean shortcut when `return_frame` is omitted: true = `full`, false = `none`."
                    },
                    "screenshot_after_ms": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 5000,
                        "default": 350,
                        "description": "Milliseconds to wait for UI settle (or delta detection window for `return_frame: \"changed\"`)."
                    },
                    "screenshot_max_long": {
                        "type": "integer",
                        "minimum": 256,
                        "maximum": 3840,
                        "default": 1568
                    },
                    "yield_to_human": {
                        "type": "boolean",
                        "default": true,
                        "description": "Human-priority input yield: when true (default), checks whether a local or remote human used mouse/keyboard within the last 1.5s, waits briefly (~3.2s) for a pause, and yields without moving the cursor if the human is continuously operating."
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "airhand_annotate",
            "description": "Draw or clear capture-excluded transparent on-screen annotations (circle, rect, arrow, text, badge) on the target computer to guide a human user or highlight next actions. Invisible to Airhand screenshots and screen capture (macOS SCK exclusion + Windows WDA_EXCLUDEFROMCAPTURE) and auto-expires after `ttl_ms` or on disconnect/Double-Esc.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": { "type": "integer" },
                    "action": {
                        "type": "string",
                        "enum": ["show", "clear"],
                        "default": "show",
                        "description": "`show` renders the provided `items`; `clear` immediately removes all active annotations for this session."
                    },
                    "display": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Target display index (defaults to current display or the observation's display)."
                    },
                    "observation_id": {
                        "type": "string",
                        "description": "Optional screenshot `observation_id`. When provided, `x, y, w, h, x2, y2` in `items` are interpreted as pixel coordinates in that screenshot; when omitted, coordinates are normalized `[0.0..1.0]` on the target display."
                    },
                    "ttl_ms": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 30000,
                        "default": 3500,
                        "description": "Auto-clear timeout in milliseconds (0..30000, default 3500; 0 keeps until next annotate/clear/disconnect)."
                    },
                    "items": {
                        "type": "array",
                        "maxItems": 16,
                        "description": "Up to 16 overlay shapes to render.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "kind": {
                                    "type": "string",
                                    "enum": ["circle", "rect", "arrow", "text", "badge"]
                                },
                                "x": { "type": "number" },
                                "y": { "type": "number" },
                                "w": { "type": "number", "description": "Width for `rect`, or radius for `circle`." },
                                "h": { "type": "number", "description": "Height for `rect`." },
                                "x2": { "type": "number", "description": "End X for `arrow`." },
                                "y2": { "type": "number", "description": "End Y for `arrow`." },
                                "label": { "type": "string", "description": "Optional short label text (or badge number/tag)." },
                                "color": {
                                    "type": "string",
                                    "enum": ["red", "blue", "green", "amber", "cyan"],
                                    "default": "red"
                                }
                            },
                            "required": ["kind", "x", "y"],
                            "additionalProperties": false
                        }
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "airhand_ui_tree",
            "description": "Query a lightweight native accessibility / UI Automation tree (macOS AXUIElement / Windows UIA) of the foreground or specified window, returning interactive controls with exact screen coordinates and `element_ref` handles (`el_<gen>_<id>`) usable directly in `airhand_action`. Password fields are strictly redacted.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": { "type": "integer" },
                    "hwnd": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional window handle (HWND on Windows / CGWindowID on macOS from `airhand_windows`). Omit or 0 for the foreground window."
                    },
                    "max_depth": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 12,
                        "default": 6
                    },
                    "max_nodes": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 200,
                        "default": 120
                    },
                    "interactive_only": {
                        "type": "boolean",
                        "default": true,
                        "description": "When true (default), returns only interactive/actionable controls and labeled containers with visible bounds."
                    },
                    "query": {
                        "type": "string",
                        "description": "Optional case-insensitive substring filter matching control role, name, or value."
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "airhand_windows",
            "description": "List top-level windows on the remote desktop or restore/focus a target window (such as WeChat / Weixin, including automatic Ctrl+Alt+W tray wake fallback when hidden in the Windows system tray).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": { "type": "integer" },
                    "action": {
                        "type": "string",
                        "enum": ["list", "focus"],
                        "default": "list"
                    },
                    "hwnd": {
                        "type": "integer",
                        "description": "Exact window handle from list."
                    },
                    "query": {
                        "type": "string",
                        "description": "Case-insensitive substring matched against window title, process_name (e.g. Weixin.exe, WeChat.exe), or class_name."
                    },
                    "wechat_hotkey_fallback": {
                        "type": "boolean",
                        "default": true,
                        "description": "If focusing WeChat/Weixin and it is hidden in the system tray, send Ctrl+Alt+W to wake it."
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "airhand_clipboard_get",
            "description": "Read the current content kind (`empty`, `text`, `files`, `image`, `other`), Unicode text, and image pixel dimensions (when an image/screenshot is present) of the remote computer's clipboard.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": { "type": "integer" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "airhand_clipboard_set",
            "description": "Set the remote computer's clipboard to either Unicode text or local files/images eagerly staged on the remote host as real native file paths (CF_HDROP on Windows, NSURL on macOS) ready for immediate Ctrl+V / Cmd+V paste into WeChat or any app.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": { "type": "integer" },
                    "text": {
                        "type": "string",
                        "description": "Unicode text to place on the remote clipboard."
                    },
                    "files": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Absolute local file paths on THIS controller machine to transfer and stage onto the remote clipboard."
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "airhand_power_and_privacy",
            "description": "Toggle read-only observation lock, remote privacy curtain, host speaker mute, lock-on-disconnect, active display selection, or trigger a remote power action (lock, sleep, reboot, shutdown).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": { "type": "integer" },
                    "read_only": {
                        "type": "boolean",
                        "description": "Toggle read-only observation lock on this active MCP session without reconnecting. Setting `read_only: false` also explicitly clears a physical Double-Esc emergency stop latch."
                    },
                    "privacy": { "type": "boolean" },
                    "mute_host": { "type": "boolean" },
                    "lock_on_disconnect": { "type": "boolean" },
                    "select_display": { "type": "integer", "minimum": 0 },
                    "power": {
                        "type": "string",
                        "enum": ["lock", "sleep", "reboot", "shutdown"]
                    }
                },
                "additionalProperties": false
            }
        }
    ]) {
        defs.append(&mut b);
    }
    Value::Array(defs)
}

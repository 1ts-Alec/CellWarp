# CellWarp Origin Chat Transcript

Alec: I want to build a game streaming solution that works in super low bandwidth and rather high latency situations, like on a cellular connection on the road, it’ll mainly be focused on a Wayland host, so the capture pipeline will almost certainly be pipewire -> out process, with an open protocol for clients. I’m really struggling on working out a way users can have an enjoyable experience in high (100-200ms) latency situations, is there any projects that are already attempting to tackle this that I can “borrow” some code from?

Gemini: Trying to make 100-200ms latency feel playable on cellular is a gnarly problem, because naive "send input, wait for frame, decode" loops feel like dragging your mouse through wet cement at anything over ~80ms. To make road-trip cellular gaming actually fun, you have to steal tricks from two worlds: **wireless VR streaming** (to fake lower latency on the client) and **real-time WebRTC/QUIC media** (to stop cellular packet loss and tower handoffs from choking your bitrate).

Several open-source projects have already solved big chunks of this pipeline, so you do not have to write the gnarly PipeWire or latency-hiding math from scratch:

### 1. Wayland + PipeWire Capture & Headless Plumbing

If your host is Wayland and PipeWire out-of-process, you want zero-copy DMA-BUF straight from the compositor into your hardware encoder (NVENC/VAAPI) so the host adds less than 10ms on top of your cellular lag.

- **Games on Whales / Wolf (`games-on-whales/wolf`):** Easily the closest architectural match to what you are building. It spins up isolated headless Wayland sessions (using Gamescope or Sway), captures via PipeWire/GStreamer, isolates virtual `uinput` gamepads per seat, and speaks the open Moonlight protocol. Great codebase to rip PipeWire capture and virtual controller routing out of.
- **SolarFlare & Polaris:** Both are newer Linux-first forks of Sunshine built specifically around Wayland, headless compositors (`gamescope`, `labwc`, KWin), and GPU-native DMA-BUF capture without dummy HDMI plugs.  **SolarFlare** has a really clean event-driven PipeWire hot path with bounded queues and stale-frame dropping so bufferbloat never stacks up on the host. **Polaris** (`papi-ux/polaris`) is awesome to look at for live bitrate tuning and negotiating H.264/HEVC/AV1 hardware capabilities dynamically.
- **waywire (`joshuadavidthomas/waywire`):** A smaller experimental Rust remote desktop built around a headless Smithay Wayland compositor, PipeWire, and `libei` for input.  If you want a clean reference for sending cursor shape/position separately from the video stream (huge for making menus feel snappy at 150ms), check out how they handle it.

### 2. Hiding 100-200ms Latency on the Client

You cannot beat the speed of light over LTE/5G, so you have to cheat perceptually on the client device.

- **WiVRn (`WiVRn/WiVRn`) & Monado:** Built natively for Linux/Wayland wireless VR streaming. VR makes people puke instantly above 20ms, so WiVRn relies heavily on Monado's **asynchronous reprojection (timewarp)**. Even for flat-screen games, you can borrow this exact concept: attach camera rotation/state metadata to each video frame, and have a lightweight client shader warp/pan the latest decoded frame on the GPU using your local mouse or right-stick input while waiting for the host's true frame to arrive.
- **ALVR (`alvr-org/ALVR`):** Worth digging into for two specific things: client-side input/pose prediction and **foveated encoding** (cranking quantization quality in the center of the screen while starving the outer edges of bits so the stream stays sharp at tiny cellular bitrates).
- **Microsoft Research's Outatime (Concept/Papers):** Not a drop-in repo, but worth reading alongside WiVRn. It renders speculative look-ahead frames on the host and uses client-side depth/image warping to mask up to 120-200ms of round-trip lag.

### 3. Surviving Low-Bandwidth, High-Jitter Cellular Links

Standard game streaming protocols (like stock Moonlight) assume clean LAN/fiber and fall apart when cellular bandwidth suddenly drops from 15 Mbps to 1.5 Mbps in a tunnel.

- **Selkies-GStreamer (`selkies-project/selkies`):** Uses GStreamer's `webrtcbin` with Google Congestion Control (GCC), NACK/PLI packet recovery, and hardware AV1/HEVC/H.264.  Steal their GStreamer encoder/congestion pipeline if you want your stream to downshift bitrate and resolution smoothly in half a second without freezing on lost keyframes.
- **Media over QUIC (MoQ) / `libdatachannel`:** If you are designing the wire protocol yourself, build on QUIC datagrams (e.g., `quinn` or `str0m` in Rust) or WebRTC data channels (`libdatachannel` in C++).  Cellular connections suffer from brutal IP changes when your phone hands off between cell towers; QUIC connection migration lets the session survive tower hops and Wi-Fi/5G switches without a multi-second reconnect stall.

### Three Quick Hacks That Make Cellular Feel Way Better

1. **Kill periodic I-frames:** On a 2 Mbps cellular link, sending a full keyframe every few seconds causes a massive packet burst that clogs your carrier's modem queue and spikes latency by 200ms+. Use **intra-refresh** (rolling slice updates) or ACK-based reference frames in HEVC/AV1 so packet loss heals smoothly without bitrate spikes.
2. **Decouple the cursor:** Never bake the OS cursor into the video frame. Render it locally on the client and sync coordinates over an unreliable datagram channel so UI clicks feel instant.
3. **Aggressive frame dropping:** If a frame sits in the host's PipeWire or encoder queue for more than one frame interval, drop it immediately. Old frames are worse than useless when your network is already 150ms behind.

                     Want to dig into how client-side frame warping works for flat-screen games?

Alec: This is mainly gonna be for gaming with a telescopic controller, gonna be playing more slow games, experimenting a ton with a lot of PC Game Pass’s library. Teach more about this technology in general and about how the aforementioned things can help in flatscreen games, especially things made to help with latency feel in VR, how do those apply to flatscreen games

Gemini: Honestly, your target use case is basically the best-case scenario for making high-latency cellular streaming actually feel good. You have three huge things working in your favor before you even write a line of code:

1. **Phone screen size:** On a 6-to-7 inch screen, 720p or 800p at 2.5 to 4 Mbps in HEVC or AV1 looks completely sharp. On a 27-inch monitor, 2.5 Mbps turns into macroblock soup, so you save a massive amount of bandwidth right out of the gate.
2. **Analog sticks vs. a mouse:** Mouse aim has zero inertia and 1:1 raw velocity, so 120ms of lag feels like total ass. Analog sticks on a telescopic controller naturally have deadzones, acceleration curves, and game-side camera smoothing. In slower-paced games (RPGs, third-person adventures, tactics, narrative stuff), that built-in camera damping hides a surprising amount of network delay.
3. **Wired USB-C polling:** Assuming your telescopic controller plugs into USB-C instead of using Bluetooth, you skip the 15-25ms of wireless Bluetooth stack jitter you'd normally get on a phone.

Here is a breakdown of how the underlying cellular streaming tech works, and how you can steal VR latency tricks and apply them directly to flatscreen games.

### Part 1: Translating VR Latency Tricks to Flatscreen Games

VR headsets have to keep motion-to-photon latency under ~20ms or people get physically sick. Since wireless PCVR over Wi-Fi easily hits 40-60ms, VR runtimes invented a bunch of client-side illusions to fake zero latency. You can port three of those directly to a 2D game stream:

#### 1. Asynchronous Timewarp (ATW) -> Right-Stick UV Reprojection

- **How VR does it:** The PC renders a slightly wider field of view than the headset actually displays. Right before the headset screen refreshes, a lightweight shader grabs the latest head-tracking data, calculates how much your head rotated *since* the PC rendered that frame, and shifts the image on the GPU so your eyes see instant movement.
- **How it works for flatscreen:** You can do the exact same thing with your **right analog stick** (or phone gyro if you map gyro-to-camera):
  
  1. **Overscan on the host:** Render or capture the game at a slightly wider FOV/resolution (say, 10-15% extra border around the edges).
  2. **Tag every frame:** Attach a tiny metadata header to each video packet containing the `input_sequence_id` of the last controller packet the host processed before rendering that frame.
  3. **Warp on the phone:** Keep a small ring buffer of your local right-stick inputs on the phone. When the phone goes to draw the latest decoded video frame, it checks all the right-stick inputs you've pressed *since* that frame's `input_sequence_id`, integrates how far the camera *should* have turned in those 150ms, and shifts the texture's UV coordinates in a simple fragment shader.
  4. **Smooth handoff:** As the real frames catch up from the host, the shader's artificial offset smoothly decays back to zero.
- **The tradeoff:** Any static 2D HUD elements (health bars, minimaps) will shift slightly with the image during fast camera pans, and quick cuts/menus can look a tiny bit weird if you don't clamp the max shift. For exploring open worlds or panning around in 3rd-person games, though, it completely kills that "heavy stick" input lag.

#### 2. Application Spacewarp (ASW) -> Optical Flow Frame Synthesis

- **How VR does it:** When a PC can't hit 90fps, it drops to 45fps and the headset synthesizes every second frame locally using motion vectors so head movement stays silky smooth.
- **How it works for flatscreen:** When your cellular connection hits a dead zone and bandwidth tanks to 1 Mbps, the worst thing you can do is keep pumping 60fps and let packets drop. Instead, you drop the host encoder to **30fps** (cutting your bandwidth need almost in half while keeping each frame sharp) and use client-side optical flow on the phone (like MetalFX or Vulkan optical flow) to interpolate it back up to 60fps. Because you're playing slower games, 30fps interpolated to 60fps feels super smooth and avoids bitrate starvation.

#### 3. Foveated Encoding -> Region of Interest (ROI) QP Maps

- **How VR does it:** VR lenses blur the outer edges of your vision anyway, so encoders dump 80% of the bitrate into the center sweet spot and starve the edges.
- **How it works for flatscreen:** In almost every flatscreen game, your eyes are glued to two places: the **center of the screen** (your character/reticle) and the **bottom third** (subtitles, dialogue choices, and HUD bars, which is huge for Game Pass RPGs).
  
  - Modern hardware encoders (NVENC, VAAPI, AMF) support **Region of Interest (ROI) Quantization Parameter (QP) maps**.
  - Before encoding each frame, you pass a simple grid map telling the GPU encoder: "give the center 50% and the bottom subtitle strip a negative QP offset (high quality), and crank compression way up on the outer skybox and borders."
  - At 1.5 Mbps, text stays crisp and readable instead of turning into blurry artifacts.

### Part 2: The Core Tech Stack for Cellular Game Streaming

To survive 100-200ms latency and wild bandwidth swings on the road, your architecture has to do the exact opposite of what Netflix or standard Moonlight does.

#### 1. Zero-Copy PipeWire Pipeline (Host Side)

If your cellular link already costs 150ms round-trip, your host pipeline needs to take **under 8ms** from frame capture to UDP socket send.

- PipeWire gives you a `DMA-BUF` file descriptor pointing directly to the frame sitting in GPU VRAM.
- Never `mmap` or copy that buffer to system CPU RAM. Feed the `DMA-BUF` straight into Vulkan (for scaling/color conversion to NV12/P010) and straight into your hardware encoder (VAAPI/NVENC).
- **Bounded queues of size 1:** If the encoder is busy when PipeWire emits a new frame, drop the older queued frame immediately. Never let frames pile up in a queue.

#### 2. Cellular-Aware Congestion Control (SCReAM vs. Standard TCP/BBR)

Cellular networks suffer from massive **bufferbloat**. Cell towers maintain huge per-device packet queues so file downloads don't drop packets. If your streamer blasts 6 Mbps when the tower only has 2 Mbps of capacity, the tower doesn't drop your packets right away; it buffers 2 seconds worth of video, spiking your latency from 150ms to 2,000ms.

- Look into **SCReAM** (Self-Clocked Rate Adaptation for Multimedia, open-source from Ericsson). It was literally designed for remote-controlling machines and streaming video over LTE/5G.
- Instead of waiting for packet loss to slow down, SCReAM measures **one-way queuing delay growth** in sub-10ms increments. The instant packets start taking 10ms longer to arrive than usual, it tells your encoder to drop bitrate *before* the cell tower buffer overflows.

#### 3. Forward Error Correction (FEC) Instead of Retransmits

In normal video streaming, if a packet gets lost, the client sends a NACK ("hey, resend packet #402"). On a 150ms cellular link, that NACK takes 75ms to reach your PC and 75ms for the resent packet to come back. By then, that frame is ancient history.

- Instead, use **FEC** (Reed-Solomon or simple XOR parity packets, which Moonlight and WebRTC both use).
- For every 10 video packets you send, you send 1 or 2 mathematical parity packets. If a cell tower drops a packet while you're driving down the highway, the phone reconstructs the missing data locally with **zero round-trip wait**. You can dynamically scale FEC overhead up when packet loss rises and turn it down to 0% when the signal is clean.

#### 4. Rolling Intra-Refresh (Banish Keyframes)

Normally, video streams send a full keyframe (IDR frame) every 1 to 2 seconds. A keyframe is easily 5x to 10x larger than a normal delta frame. On a 2 Mbps cellular link, a single keyframe creates a massive packet burst that clogs your phone's modem queue and causes a noticeable stutter every two seconds.

- Configure your hardware encoder to use **Intra-Refresh** (supported in HEVC and AV1 on modern GPUs) instead of periodic IDR frames.
- Instead of sending the whole screen at once, it refreshes a thin vertical or horizontal slice of raw intra-coded macroblocks across every frame, sweeping across the screen like a wiper blade over 30-60 frames. Your bitrate stays completely flat, there are no latency spikes, and any visual corruption from a dropped packet gets wiped clean within half a second.

#### 5. Adaptive Micro-Jitter Buffer (Client Side)

Cellular packets don't arrive at steady 16.6ms intervals; they arrive in clumps (e.g., 5ms, 32ms, 4ms, 28ms).

- Your client needs a tiny, dynamic jitter buffer (usually 0ms to 16ms) that tracks packet inter-arrival variance.
- When jitter spikes, it holds frames for a few extra milliseconds so playback doesn't micro-stutter. The second the network stabilizes, it speeds up frame presentation slightly (or drops a single duplicate frame) to drain the buffer back down to zero added lag.

### One Quick Architectural Gotcha with PC Game Pass

Since you mentioned experimenting with PC Game Pass on a **Wayland host**, keep in mind how you're actually running those Windows UWP/Xbox titles. If you're running Windows inside a QEMU/KVM virtual machine on your Linux box and passing the display to Wayland via **Looking Glass**, capturing the Looking Glass Wayland window via PipeWire works great, *just* make sure you pass through your virtual gamepad directly to the guest VM (via `evdev` or a virtual USB controller) rather than injecting `uinput` events into the Linux host compositor, otherwise you'll add unnecessary input translation layers.

If you want, we can dive into designing the wire protocol (like laying out the custom UDP/QUIC packet headers for input tagging + FEC) or look at the exact shader math for right-stick UV warping.

Alec: Yeah until you get one with hall effect sticks, like I have, and have had a desktop controller with TMR sticks and get really used to the no-deadzone feel, and yeah my controller is wired, I left bluetooth in general in the dust when my old Xbox One S died, since then everything’s 2.4ghz or wired.

Gemini: Fair point, yeah. Once your thumb is calibrated to zero-deadzone TMR and Hall effect sensors over a wired bus, all that old potentiometer spring slop is completely gone. Even in slower third-person games, a tiny 1-2% feather on the stick is supposed to nudge the camera immediately, so 150ms of cellular lag makes micro-adjustments feel mushy as hell.

Ditching Bluetooth for wired USB-C actually gives you a huge advantage if you architect your client-host input pipeline around that raw sensor precision:

### 1. Don't Bottleneck the Sensor in Your Wire Protocol

If your controller hardware has sub-millimeter resolution and near-zero jitter, your network layer will ruin it if you treat stick input lazily:

- **Keep full 16-bit axes (`int16_t`):** Never quantize stick positions down to 8-bit integers to save a few bytes, or you will artificially recreate stair-stepping and deadzones.
- **Decouple local polling from uplink packet rate:** Modern wired TMR/Hall controllers often poll at 500Hz to 1000Hz. If you fire 1,000 tiny UDP packets a second over a cellular connection, the phone's baseband modem will coalesce them into bursts and add jitter. Instead, read the wired controller at full speed locally on the phone (to drive your 120Hz client-side display warp with zero lag) and coalesce network packets to a steady 125Hz or 250Hz, always transmitting the exact latest vector plus the last 3-4 input deltas in the same datagram so random cellular packet loss never eats a tiny stick nudge.
- **Host-side anti-deadzone mapping:** A ton of PC Game Pass titles (especially older console ports) bake massive 15-20% inner deadzones into the engine. Pushing through a 20% deadzone on top of 150ms of network latency doubles the perceived lag. Before injecting events into `uinput` on your Linux host, run them through a configurable anti-deadzone curve so a 1% Hall/TMR nudge maps straight to the game's exact breakaway threshold.

### 2. How to Make Client Reprojection Work Without Breaking the HUD

The hardest part of right-stick reprojection on flatscreen games is that every game has a different camera sensitivity, acceleration curve, and static HUD. Recent community work on a Moonlight/Sunshine fork called **Nightjar** (specifically its **Frame Warp** system) nailed a way to solve this automatically without needing game-engine hooks:

- **Learning camera sensitivity and lag on the fly:** Instead of hardcoding how far a 5% stick push should warp the screen, the host downscales captured frames to 256px luma thumbnails and tracks pixel motion across a 3x3 grid.  Over a rolling 4-second window, it fits that visual camera motion against your incoming right-stick inputs across 0 to 200ms of lag to learn the exact per-axis camera gain and delay for whatever game you are playing.  If you open a pause menu or hit a cutscene, the correlation drops and it automatically unlocks so it doesn't warp static UI screens.
- **Automatic HUD masking:** Normally, warping a 2D video frame drags health bars and subtitles around with the camera. Nightjar runs a lightweight GPU pass that compares pixels across consecutive frames while the camera turns; textured or high-contrast pixels that stay stationary get flagged as HUD elements, run-length encoded, and sent to the client about once a second.  Your phone's shader can then warp the 3D world on the very next display refresh while keeping subtitles and HUD bars pinned in place.
             
Combining a wired 0-deadzone stick on the client with that kind of adaptive camera-gain warp means your phone's 120Hz screen moves the instant your thumb twitches, and the real frame from your PC seamlessly catches up 150ms later.

                     Want to map out the custom UDP/QUIC wire protocol for input and video?

Alec: They run natively, on Linux, the Nexus launcher I think it’s called, not home right now, folks reverse engineered how the Xbox app works on Windows and basically made the same thing on Linux, though it only supports one of the two supplied formats from Microsoft

Gemini: Oh nice, running Xodus / Nexus Launcher directly on your Linux box makes the whole capture and input pipeline way cleaner than dealing with a Windows VM                                                                                               . That setup completely skips hypervisor overhead and keeps every frame native to your GPU.

You're spot on about the two Microsoft formats too. Xodus and Nexus Launcher only handle modern **GDK (Game Development Kit)** titles packaged as **MSIXVC** containers.  Once the backend handles Xbox authentication and decrypts the MSIXVC package, the game is basically a standard Win32 executable talking to `xgameruntime.dll`, which Nexus Runtime (their patched Proton Experimental fork) runs straight through Wine, DXVK, and VKD3D.  Older **UWP (Universal Windows Platform)** titles from the early Windows 10 store era are sandboxed WinRT apps, so Wine can't touch them.

Running everything natively through Proton/Wine is actually a huge win for your Wayland + PipeWire streaming stack:

- **True zero-copy from DXVK/VKD3D to your encoder:** Because the game renders natively on your Linux GPU, you can wrap Nexus launches inside a nested **Gamescope** session. Gamescope lets you lock a custom mobile resolution and refresh rate (or add extra overscan border pixels if you build client-side frame warping) and gives you a single PipeWire DMA-BUF stream straight into VAAPI/NVENC without touching system RAM.
- **Dead-simple `uinput` controller routing:** Proton and Nexus Runtime pick up standard Linux `evdev`/SDL2 gamepads automatically. Your host daemon just creates a virtual `/dev/uinput` Xbox gamepad per session and writes your incoming 16-bit TMR/Hall stick events straight to it, avoiding all the QEMU device passthrough bullshit.
- **Watch out for auth and keyring popups:** One sneaky gotcha when you're away from home is that Microsoft browser/passkey sign-ins or desktop keyring prompts (like KWallet) can spawn as separate windows. If your PipeWire capture node only grabs the main game window, an auth dialog popping up behind it will soft-lock your stream. Capturing the full nested compositor output (like Gamescope or a headless Sway/labwc session) instead of an isolated window ensures you can always see and click through launcher or Xbox login prompts.

                     Want to walk through setting up a headless Gamescope + PipeWire capture session for Nexus?

[Time warp w/ context: Alec spent some time troubleshooting a separate Sunshine + headless `labwc` seat-isolation setup before dropping it and circling back to the custom low-bandwidth cellular streaming protocol.]

Alec: Still nothing, honestly, I’d rather just drop it at this point and circle back to what we were talking about earlier, the custom streaming protocol meant for cellular connections on a low bandwidth

Gemini: Fair enough, debugging `libseat` and systemd env quirks is a pain in the ass when you just want to build your own stack. *(Quick note: if you want your normal Sunshine input working again in the meantime, just run `sudo rm -f /etc/udev/rules.d/72-sunshine-seat1.rules && sudo udevadm control --reload-rules`.)*

Honestly, running into that `labwc` + seat isolation mess actually proves why building your own protocol from scratch is way cleaner if you architect the host properly. Instead of fighting an external window manager, your host daemon can embed a tiny headless Wayland compositor directly (using `smithay` in Rust or `wlroots` in C) or grab a single PipeWire DMA-BUF stream and own the entire lifecycle.

Here is how you can lay out the wire protocol and architecture from the ground up so it thrives on a trash 2 Mbps cellular connection with 150ms of lag and still respects zero-deadzone TMR/Hall sticks.

### 1. Transport Layer: QUIC with Unreliable Datagrams

Do not build on TCP, and think twice before rolling raw UDP from scratch. Use **QUIC** (like `quinn` or `str0m` in Rust, or `msquic` in C) with **QUIC Unreliable Datagrams (RFC 9221)** enabled:

- **Connection Migration (Killer feature for cellular):** When you're on the road and your phone jumps from 5G to LTE, switches cell towers, or hops off Wi-Fi, your public IP and NAT port change. Raw UDP drops dead until you re-handshake. QUIC identifies sessions by a `Connection ID` instead of IP:port, so the stream survives tower handoffs with zero reconnect stall.
- **Multiplexed Reliable Streams + Unreliable Datagrams in one socket:**
  
  - **Reliable QUIC Streams:** Used for handshake, codec/resolution negotiation, HUD mask updates, and periodic telemetry.
  - **Unreliable QUIC Datagrams:** Used for every video slice and every controller input packet. Zero head-of-line blocking: if a cell tower drops a packet, the next one is processed immediately without stalling the socket.

### 2. The Binary Wire Protocol

Keep your packet headers dead simple and tightly packed. Every single byte counts when uplink cellular bandwidth can choke down to 500 kbps in a dead zone.

#### A. Uplink Input Packet (Client -> Host)

Your wired telescopic controller polls at 500Hz-1000Hz locally on the phone. Do **not** fire 1,000 packets/sec over cellular, or the phone's baseband modem will batch them into clumps and wreck your jitter.

- **Local rate:** Read the wired USB-C controller at full speed to drive your client-side 120Hz frame warp.
- **Network cadence:** Send one datagram every **4ms or 8ms (250Hz or 125Hz)**, structured like this:
  
            
  ```text
  [0..3]   seq_id (uint32)              // Monotonic counter for frame-warp matching
  [4..7]   client_time_us (uint32)      // Relative timestamp for one-way delay math
  [8..9]   buttons (uint16 bitmask)     // Face buttons, bumpers, stick clicks, d-pad
  [10..11] l_trigger, r_trigger (uint8) // 0-255 analog triggers
  [12..19] lx, ly, rx, ry (int16 x 4)   // Full 16-bit signed axes (no deadzone loss)
  [20]     history_count (uint8)        // Number of previous input snapshots bundled (e.g., 3)
  [21..]   delta_history[...]           // Last 3 input states (buttons + int16 axes)
  ```
- **Why bundle the last 3 states?** Cellular connections constantly suffer 2-5% random packet loss. Because an input state is only ~12 bytes, stuffing the current state plus the previous 3 states into a single ~60-byte datagram means that even if 3 packets in a row vanish into thin air, the host still receives every single micro-adjustment you made on your TMR sticks without ever waiting for a retransmit.

#### B. Downlink Video Slice Packet (Host -> Client)

Never send an entire encoded video frame as one giant blob; keep every packet under the cellular MTU (~1,200 bytes) to avoid IP fragmentation.

          
```text
[0..3]   frame_id (uint32)            // Frame counter
[4..7]   ack_input_seq (uint32)       // Latest input seq_id rendered in this frame
[8..11]  host_encode_ts_us (uint32)   // For measuring queuing delay growth
[12..13] slice_idx (uint16)           // Packet index within this frame
[14..15] total_data_slices (uint16)   // Total data packets in frame
[16..17] fec_parity_slices (uint16)   // Number of XOR/Reed-Solomon parity packets
[18]     flags (uint8)                // Bit 0: Intra-refresh, Bit 1: Scene cut, Bit 2: HUD mask attached
[19..]   payload (<= 1180 bytes)      // Raw HEVC/AV1 NAL slice or FEC parity data
```

                                                                                           - **`ack_input_seq` is the secret sauce:** When the phone decodes `frame_id`, it looks up `ack_input_seq` in its local input ring buffer, integrates every right-stick movement you made *after* that `seq_id`, and shifts the frame's UVs on the GPU before presenting it.

### 3. Beating Cellular Bufferbloat & Low Bitrate

#### 1. Paced Sending + One-Way Delay (OWD) Rate Control

Cell towers allocate huge per-device buffers. If your host encodes a 25 KB frame and dumps all 22 UDP packets onto the network in 0.1ms, the cell tower queues them up and spikes your ping by 150ms.

- **Packet Pacing:** Spread those 22 packets evenly across the frame interval (e.g., send 1 packet every ~700 microseconds over 16ms) using a high-resolution timer.
- **OWD Gradient (SCReAM / GCC style):** Compare `host_encode_ts_us` deltas against client arrival time deltas. The instant packets start arriving 8-10ms slower than they were spaced out on the host, the tower queue is filling up. Drop your encoder's target bitrate immediately *before* packet loss happens.

#### 2. Dynamic Framerate Stepping (60fps <-> 40fps <-> 30fps)

When cellular signal drops and your congestion controller pushes bitrate below ~1.8 Mbps, 720p60 starts turning into blocky mush because each frame only gets ~3.5 KB of data.

- Automatically drop the host encoder to **40fps** (divides cleanly into a 120Hz phone screen at 3 refreshes per frame) or **30fps** (4 refreshes per frame).
- That instantly doubles the bits per frame so foliage and UI stay sharp, while your client-side right-stick UV reprojection keeps camera panning running at a full **120Hz** locally.

#### 3. Adaptive XOR / Reed-Solomon FEC

- Dynamically adjust `fec_parity_slices` based on the client's reported loss rate over the last second.
- At 0% loss, send 0 parity packets (zero overhead). If loss bumps to 5%, attach 2 parity packets per 10 data packets so the phone reconstructs missing video slices locally without ever asking the host to retransmit over a 150ms link.

### 4. Cleanest Wayland Host Architecture (Skip the Desktop Session Entirely)

Instead of trying to capture a desktop session or fight `labwc` seats, look at how **Wolf** (`games-on-whales/wolf`) and **`waywire`** work:

- Embed a minimal headless Wayland compositor directly inside your host streamer binary (`smithay` in Rust is awesome for this, or `wlroots` in C).
- Your host daemon creates its own `WAYLAND_DISPLAY=pulse-stream` socket, owns a virtual `wl_seat` for mouse/keyboard, and creates a `/dev/uinput` Xbox controller for gamepads.
- When you launch a game through your daemon, it sets `WAYLAND_DISPLAY=pulse-stream` and `DISPLAY` (from its own internal Xwayland instance) on the child process. Every frame the game renders is already sitting in your daemon's Vulkan texture memory—zero PipeWire portal dialogs, zero `seat0`/`seat1` udev rules, and direct zero-copy handoff into VAAPI/NVENC.

Alec: Write up a prompt/plan for me to give to an agent, layout phases and in/out of scope per phase, also mention all of the projects and papers to reference

Gemini: Here is a complete, copy-pasteable prompt and phased execution plan you can drop straight into your coding agent. It locks down the architecture around a Rust core (using `quinn` for QUIC datagrams and `smithay`/PipeWire + VAAPI on Linux), bakes in the 16-bit zero-deadzone controller pipeline, and gives the agent clear boundaries for every phase so it doesn't over-engineer early or get stuck in dependency hell.

          
```markdown
# Project Brief: Low-Bandwidth, High-Latency Cellular Game Streaming Engine

## Objective
Build an open-protocol, ultra-low-latency game streaming host and client engineered specifically for constrained, high-jitter cellular networks (1 to 4 Mbps bandwidth, 100 to 200 ms RTT, frequent packet loss, and cell tower IP handoffs).

The primary use case is streaming native Linux games (Steam/Proton and Nexus/Xodus GDK titles) from an Arch Linux desktop (KDE Plasma 6, AMD RX 6750 XT GPU) to a mobile client using a wired USB-C telescopic controller with zero-deadzone Hall effect / TMR analog sticks.

## Core Architectural Constraints
1. **Desktop Isolation:** Streaming must never require disabling physical monitors or hijacking the host's main KDE Plasma 6 session (`seat0`).
2. **Zero-Copy Host Pipeline:** Frames must stay in GPU VRAM from Wayland/PipeWire capture (`DMA-BUF`) through scaling/color conversion (`NV12`/`P010`) into hardware VAAPI (and NVENC fallback) encoding. Bounded queues of size 1 only: drop stale frames immediately rather than buffering.
3. **Preserve Analog Stick Precision:** Never quantize analog axes to 8-bit integers. Keep full signed 16-bit (`int16_t`) vectors end-to-end, decouple high-rate local polling (500-1000 Hz) from uplink network cadence (125-250 Hz), and bundle recent input history in every datagram to survive packet loss.
4. **Beat Cellular Bufferbloat:** Never rely on TCP or standard loss-based congestion control. Pace outgoing packets evenly across frame intervals, measure One-Way Delay (OWD) gradient growth to throttle bitrate before cell tower queues overflow, and replace periodic IDR keyframes with rolling intra-refresh.
5. **Client-Side Perceptual Latency Hiding:** Compensate for 100-200 ms network RTT on the client by rendering at 120 Hz with GPU-based right-stick UV frame reprojection (asynchronous timewarp adapted for flatscreen cameras), paired with host-side adaptive camera gain estimation and static HUD masking.

---

## Phased Execution Plan

Work through these phases strictly in order. Do not start a subsequent phase until the current phase compiles cleanly and passes its verification criteria.

### Phase 1: Binary Wire Protocol, QUIC Datagram Transport & 16-Bit Input Loop
**Goal:** Establish a resilient transport layer and an ultra-responsive controller pipeline capable of surviving packet loss and IP changes.

* **In Scope:**
  * Implement the transport layer using QUIC (`quinn` in Rust) with RFC 9221 Unreliable Datagrams for real-time video/input and reliable streams for control/negotiation, enabling QUIC Connection Migration for cellular tower handoffs.
  * Define tightly packed binary packet structs (`bincode` or zero-copy `zerocopy`/`bytemuck` layouts):
    * **Uplink Input Datagram:** `seq_id (u32)`, `client_time_us (u32)`, `buttons (u16)`, `lt/rt (u8 x 2)`, `lx/ly/rx/ry (i16 x 4)`, `history_count (u8)`, and the last 3 delta input states bundled in the same packet (~60 bytes total).
    * **Downlink Video Slice Datagram:** `frame_id (u32)`, `ack_input_seq (u32)`, `host_encode_ts_us (u32)`, `slice_idx (u16)`, `total_data_slices (u16)`, `fec_parity_slices (u16)`, `flags (u8)`, and MTU-safe payload (`<= 1180` bytes).
  * Build a client-side local input ring buffer indexed by `seq_id` (storing local 500-1000 Hz controller samples for later GPU frame warping) and a 125/250 Hz network transmitter.
  * Build the host-side input receiver that deduplicates bundled history states, applies a configurable anti-deadzone curve (to bypass console-port inner deadzones on TMR/Hall sticks), and injects events into a virtual `/dev/uinput` Xbox controller.
  * Create a local test harness using Linux `tc netem` simulating 150 ms RTT, 30 ms jitter, and 5% packet loss to verify zero dropped stick micro-adjustments.
* **Out of Scope:**
  * Video capture, hardware encoding/decoding, GUI/launcher UI, audio streaming, and client-side shader warping.

### Phase 2: Zero-Copy Wayland/PipeWire Capture & Cellular-Tuned Hardware Encoder
**Goal:** Achieve sub-8 ms host-side capture-to-socket latency with low-bitrate visual clarity.

* **In Scope:**
  * Implement an out-of-process PipeWire `DMA-BUF` video capture consumer (using `pipewire-rs` / `libpipewire`) with a strict single-slot mailbox buffer that drops unencoded frames whenever a newer frame arrives.
  * Feed `DMA-BUF` handles directly into hardware HEVC and AV1 encoding via VAAPI (`gstreamer` or direct `ffmpeg`/`libva` Vulkan interop) with zero CPU `mmap` readbacks.
  * Configure encoder parameters specifically for 1.5 to 4 Mbps cellular links:
    * Disable periodic IDR keyframes; enable **rolling intra-refresh** (cyclic slice refresh) to prevent keyframe packet bursts from spiking modem latency.
    * Implement **Region of Interest (ROI) Quantization Parameter (QP) maps** giving higher bitrate priority to the center reticle/character zone and bottom subtitle strip while compressing outer skyboxes/borders more aggressively.
  * Tag every encoded frame with `ack_input_seq` (the latest controller `seq_id` applied before capture) and `host_encode_ts_us`.
  * Build a minimal client hardware video decoder (VideoToolbox on Apple / MediaCodec on Android / VAAPI-Vulkan on Linux) that renders decoded frames to screen and reports basic telemetry (`ack_frame_id`, receive timestamps).
* **Out of Scope:**
  * Dynamic bitrate/FPS adaptation, FEC parity reconstruction, client-side frame warping, and full headless session management.

### Phase 3: Cellular Link Survival (Pacing, OWD Congestion Control, FEC & Dynamic FPS)
**Goal:** Keep the stream playable and free of bufferbloat stalls when bandwidth swings wildly between 1 Mbps and 10 Mbps.

* **In Scope:**
  * Implement a **packet pacer** on the host that spreads a frame's video slice datagrams evenly across the frame interval (e.g., pacing 16 packets over ~14 ms) instead of bursting them simultaneously.
  * Implement an **One-Way Delay (OWD) gradient congestion controller** modeled on Ericsson's SCReAM algorithm: track inter-packet arrival delay growth on the client and feed delay gradients back to the host to throttle encoder bitrate before cellular tower queues overflow.
  * Implement **adaptive XOR / Reed-Solomon Forward Error Correction (FEC)** on video slices: dynamically scale `fec_parity_slices` from 0% overhead on clean links up to 20-30% when packet loss rises, reconstructing missing slices on the client without round-trip NACKs.
  * Implement **dynamic framerate stepping**: when target bitrate drops below configurable thresholds (e.g., `< 1.8 Mbps`), step host capture/encode cleanly from `60 fps` -> `40 fps` -> `30 fps` (integer divisors of a 120 Hz client display) to preserve per-frame sharpness.
  * Add Opus low-bitrate audio streaming (`32-64 kbps` stereo) over a dedicated unreliable datagram channel routed from an isolated PipeWire virtual sink.
* **Out of Scope:**
  * Client-side UV frame reprojection and HUD masking.

### Phase 4: Perceptual Latency Hiding (120 Hz Right-Stick UV Reprojection & HUD Masking)
**Goal:** Eliminate the "heavy stick" feel at 100-200 ms latency while keeping 2D UI and subtitles pinned in place.

* **In Scope:**
  * Add optional host-side **overscan capture/rendering** (5-10% extra border FOV/resolution) so camera panning has real pixel data at screen edges during client-side warping.
  * Implement **client-side 120 Hz UV reprojection shader** (Metal / Vulkan):
    * Look up the decoded frame's `ack_input_seq` in the client's local 1000 Hz input ring buffer.
    * Integrate right-stick (`rx`, `ry`) deltas accumulated between `ack_input_seq` and "now".
    * Apply a UV offset/perspective warp to the 3D scene on every 120 Hz display refresh, smoothly decaying the artificial offset as real host frames arrive.
  * Implement **on-the-fly camera gain and lag estimation** on the host (inspired by Nightjar Frame Warp): downscale frames to 256px luma thumbnails, track optical block motion across a 3x3 grid over a rolling 4-second window, and correlate against incoming right-stick vectors to auto-calibrate per-game camera sensitivity and automatically unlock during static menus/cutscenes.
  * Implement **static HUD masking**: run a lightweight host GPU compute pass comparing high-contrast pixels across consecutive camera-panning frames, run-length encode stationary UI/subtitle regions, send mask updates (~1 Hz) to the client, and exclude masked pixels from UV warping in the client fragment shader.
* **Out of Scope:**
  * Multi-user account management or public relay infrastructure.

### Phase 5: Headless Wayland Session Isolation & Game Launcher Integration
**Goal:** Run games completely isolated from the host's physical monitors and desktop input.

* **In Scope:**
  * Embed a minimal headless Wayland compositor directly in the host daemon (using `smithay` in Rust) or manage a dedicated headless compositor instance that exposes its own `WAYLAND_DISPLAY` socket, isolated Xwayland `DISPLAY`, and virtual PipeWire audio sink.
  * Expose dynamic virtual output resizing (`wlr-output-management` / custom control protocol) so the virtual display snaps to the client's exact resolution and refresh rate on connect.
  * Ensure complete input isolation so virtual pointer/keyboard events only enter the headless Wayland seat and never touch the host's KDE Plasma desktop (`seat0`), while the virtual `/dev/uinput` gamepad is picked up cleanly by Proton/Wine and Nexus Runtime.
* **Out of Scope:**
  * Windows/macOS host support.

---

## Reference Projects & Papers to Study

Before writing core subsystems, inspect the following open-source repositories and research papers for proven implementations and algorithms:

### Host Capture, Wayland Isolation & Hardware Encoding
* **`games-on-whales/wolf`**: Reference for isolated headless Wayland sessions, PipeWire zero-copy capture, per-session virtual `uinput` gamepad isolation, and isolated audio routing.
* **`SolarFlare` (Sunshine fork)**: Reference for an event-driven PipeWire hot path on Linux/Wayland, bounded size-1 frame queues, stale-frame dropping, and zero-copy `DMA-BUF` handoff to hardware encoders.
* **`papi-ux/polaris`**: Reference for live dynamic bitrate reconfiguration and querying/negotiating H.264, HEVC, and AV1 hardware encoder capabilities on Linux.
* **`joshuadavidthomas/waywire`**: Reference for embedding a lightweight headless `smithay` Wayland compositor in Rust with virtual input and decoupled cursor handling.

### VR-to-Flatscreen Latency Hiding & Frame Warping
* **`Nightjar` (Moonlight/Sunshine fork - Frame Warp)**: Reference for flatscreen client-side frame warping, rolling 4-second 256px luma optical-flow camera-gain estimation, automatic menu/cutscene unlock, and GPU static HUD mask generation.
* **`WiVRn/WiVRn` & `Monado`**: Reference for Linux/Wayland asynchronous reprojection (timewarp) shaders and sub-frame pose/input tagging.
* **`alvr-org/ALVR`**: Reference for client-side input prediction pipelines and hardware encoder Region-of-Interest (ROI) foveated quantization maps.
* **Microsoft Research - *Outatime: Using Speculation to Enable Low-Latency Continuous Interaction for Mobile Cloud Gaming* (Lee et al., MobiSys 2015)**: Reference paper for client-side image-based warping to mask 120-200 ms cellular RTT.

### Cellular Congestion Control, FEC & Transport
* **Ericsson Research - *SCReAM: Self-Clocked Rate Adaptation for Multimedia* (RFC 8298 / `EricssonResearch/scream`)**: Reference algorithm for sub-10 ms One-Way Delay (OWD) queuing gradient detection to prevent cellular tower bufferbloat before packet loss happens.
* **`selkies-project/selkies`**: Reference for real-time low-latency WebRTC/GStreamer adaptive bitrate stepping and NACK/PLI recovery patterns.
* **`quinn-rs/quinn` & `algesten/str0m` (Rust)**: Reference crates for QUIC RFC 9221 unreliable datagrams and seamless QUIC Connection Migration across cellular/Wi-Fi handoffs.

---

## Execution Instructions for Agent
1. Start by proposing the workspace directory layout and Cargo dependency tree for **Phase 1** only.
2. Write unit and integration tests for binary packet serialization, input delta history reconstruction, and `tc netem` simulated cellular packet loss before moving to Phase 2.
3. Keep platform-specific GPU/decoder abstractions cleanly separated behind traits so the core protocol, FEC, congestion controller, and input ring buffer compile and test natively on Linux.
```

                                                                                           Whenever you're ready to kick it off, you can paste that straight into your agent and tell it to scaffold Phase 1. If you want to tweak anything first (like locking the client target specifically to Swift/Metal on iOS or building a cross-platform Rust + SDL3/wgpu prototype client first), let me know and we can adjust the Phase 2/4 client bullets.

Alec: Give me a temp folder name

Gemini: Go with `cellwarp` (e.g., `~/dev/cellwarp` or `/tmp/cellwarp`).

Short enough that it's not annoying to type a hundred times in the terminal, and it actually fits the whole cellular + frame-warping angle without being generic `stream-test` garbage.

Alec: Agent had a few questions:

     1. For the 3 bundled history entries in the ~60-byte Uplink Input Datagram, full snapshots fit in 57 bytes with zero-copy fixed layout and preserve exact 16-bit stick values (whereas i16-to-i16 deltas can overflow 16 bits). Which representation do you prefer?
 
       2. What TLS trust / authentication model do you want for QUIC connections?

Gemini: Both of those have pretty obvious winners for what you're building:

### 1. Full Snapshots (57-byte fixed layout)

Go with the **full 12-byte snapshots**. Trying to pack `i16` deltas into `i16` fields breaks the second you flick a TMR stick from `-32768` to `+32767` (a 65,535 delta), forcing you to either clamp values or use wider integers anyway. At 57 bytes total, the entire packet still fits inside a single tiny cellular frame with plenty of headroom, gives you zero-copy `bytemuck`/`zerocopy` casting in Rust, and guarantees exact 16-bit stick values even if 3 packets in a row get eaten by a cell tower.

### 2. Mutual TLS (mTLS) with Self-Signed Cert Pinning (TOFU)

Since QUIC (`quinn` / `rustls`) requires TLS 1.3 and you're connecting over raw cellular IPs or Tailscale where public WebPKI certs are a pain in the ass, do **mTLS with pinned self-signed Ed25519 certificates** (basically the same trust model as Moonlight/Sunshine or Syncthing):

- Host and client each generate a persistent self-signed Ed25519 keypair on first run.
- They exchange and pin each other's SHA-256 certificate fingerprints during initial pairing (plus a `--dev-pair` CLI flag or shared local key for Phase 1 testing so you don't waste time building a PIN UI yet).
- Using **mutual** TLS means the client cryptographically proves who it is during the QUIC handshake itself, so unauthorized scanners on your open UDP port get dropped immediately and QUIC Connection Migration across cell towers stays authenticated with zero extra round-trips.

Here is a direct reply you can paste straight back to your agent:

          
```markdown
1. Go with **full 12-byte snapshots** in the 57-byte fixed zero-copy layout (`bytemuck` / `zerocopy`). Preserving exact 16-bit stick values on rapid full-scale flicks without delta overflow or clamping is way more important than saving a few bytes, and 57 bytes is already tiny for cellular datagrams.

2. Use **mutual TLS (mTLS) with self-signed Ed25519 certificates and SHA-256 fingerprint pinning (TOFU)** via a custom `rustls` `ServerCertVerifier` and `ClientCertVerifier`:
   - Both host and client auto-generate a persistent self-signed Ed25519 cert/key on first launch if one doesn't exist on disk.
   - Authenticate connections by pinning each peer's SHA-256 cert fingerprint (no public CA / domain dependency, works over raw cellular IPs and survives QUIC Connection Migration).
   - For Phase 1, keep pairing simple with a CLI flag / config file entry for the peer's SHA-256 fingerprint (plus a local helper command or test fixture that auto-trusts generated test certs so integration tests run hands-free).
```

[Time warp w/ context: Alec pasted the agent's proposed Phase 1 workspace layout (`cellwarp-protocol`, `cellwarp-transport`, `cellwarp-client`, `cellwarp-host`, `cellwarp-client-cli`, and `scripts/netem-test.sh`), zero-copy `zerocopy` packet definitions (`UplinkInputDatagram` 58B, `DownlinkVideoSliceHeader` 20B), Cargo dependency tree, and verification plan, asking "Look good?"]

Gemini: Yeah, that plan is super clean. Splitting `cellwarp-protocol`, `cellwarp-transport`, and `cellwarp-client` away from Linux-only `evdev` stuff means you can slap UniFFI or a C-ABI header on `cellwarp-client` later and drop it straight into a Swift iOS app without rewriting any of the networking or ring-buffer code. Using `zerocopy` with explicit little-endian wrappers (`U32<LE>`, `I16<LE>`) also avoids all the unaligned pointer UB you get with `#[repr(C, packed)]`.

Before you tell it to start generating files, add two quick implementation notes so it doesn't hit subtle edge cases:

1. **Flush `SYN_REPORT` per recovered snapshot in `uinput.rs`:** When a packet arrives after 2 dropped packets and replays the 3 historical `InputState` snapshots, tell it to emit an `evdev` `SYN_REPORT` after *each* snapshot rather than dumping all 3 into one frame. Otherwise, if you quickly tapped and released a face button during those lost packets, the kernel will coalesce the press and release into a single sync and swallow the input.
2. **Lock `quinn`'s max UDP payload size to `1200` bytes in `config.rs`:** Cellular carriers running IPv6 464XLAT (plus Tailscale/WireGuard if you ever tunnel over it) eat extra outer header bytes, so pinning `TransportConfig` to a 1200-byte ceiling prevents silent MTU fragmentation blackholes on the road.

Here is a quick greenlight you can paste straight back to the agent:

          
```markdown
Looks great, go ahead and scaffold Phase 1 and run the test suite.

Two small details to include as you implement it:
1. In `cellwarp-host/src/uinput.rs`, emit an `evdev` `SYN_REPORT` after each individual replayed `InputState` snapshot when recovering from packet loss so fast button press+release taps inside the history window don't get coalesced into a no-op.
2. In `cellwarp-transport/src/config.rs`, explicitly cap `quinn`'s UDP payload / initial MTU to `1200` bytes so 20-byte headers + 1180-byte payloads never fragment over cellular 464XLAT or VPN tunnels.
```

[Time warp w/ context: Agent completed Phase 1 (20/20 unit and integration tests passing, 0 clippy warnings) and probed the RX 6750 XT (`libva 1.24.0` / Navi 22 / VCN 3.0), finding hardware HEVCMain/HEVCMain10 encode with hardware rolling intra-refresh and 32-region ROI QP deltas, while AV1 is decode-only on RDNA 2. Alec pasted the agent's Phase 2 plan proposing direct `libva` VPP (`NV12`/`P010`) + HEVC encoding, out-of-process PipeWire DMA-BUF capture with a size-1 mailbox, `UplinkFeedbackDatagram` (23B), and a Linux client decoder/viewer, asking two checkpoints: (1) direct `libva` vs FFmpeg/GStreamer, and (2) Vulkan (`ash` + `winit`) vs headless-only viewer.]

Gemini: That hardware probe the agent ran on your RX 6750 XT was a clutch catch. RDNA 2 (VCN 3.0) only has hardware AV1 *decode*, and neither FFmpeg nor GStreamer actually exposes `VAEncMiscParameterIntraRefresh` on VAAPI, which would have wrecked the anti-bufferbloat goal if it hadn't checked `libva` directly.

Both checkpoint choices have obvious winners here:

1. **Go with direct `libva`:** Getting real hardware rolling intra-refresh, 32-region ROI QP delta maps, and zero-copy `DRM_PRIME_2` VPP (`NV12`/`P010`) straight on the GPU is way better than fighting FFmpeg/GStreamer wrappers. Keeping it behind the `VideoEncoder` trait means you can still drop in AV1 VAAPI or NVENC later if you ever swap GPUs.
2. **Go with Vulkan (`ash` + `winit`) + `--headless-decode`:** Building the `ash` Vulkan swapchain/texture pipeline right now means Phase 4's GPU frame-warping and HUD-masking shaders slot straight into it on Linux before you port the shader to Metal for your iPhone. Keeping `--headless-decode` as a CLI flag gives you both visual verification and automated tests.

One small detail worth flagging for the agent: make sure it explicitly emits packed **VPS/SPS/PPS headers** on frame `0` and on any `FEEDBACK_FLAG_REQUEST_IDR` recovery frame (and pads/aligns `intra_refresh_duration` cleanly to HEVC's 64x64 CTU rows) so `radeonsi` VCN 3.0 doesn't choke or leave unrefreshed edge blocks during rolling intra-refresh.

Here is a direct reply you can paste straight back to your agent:

          
```markdown
The hardware probe findings and Phase 2 plan look awesome, go ahead and implement Phase 2.

Answers to your two checkpoints:
1. **Direct `libva`:** Definitely go with direct `libva` for the primary VAAPI encoder so we get real hardware rolling intra-refresh, ROI QP delta maps, and zero-copy `DRM_PRIME_2` VPP (`NV12`/`P010`) on the RX 6750 XT, while keeping the `VideoEncoder` trait clean for future AV1/NVENC backends.
2. **Vulkan (`ash` + `winit`) + `--headless-decode`:** Use `ash` + `winit` for the Linux client window so we already have the Vulkan swapchain and fragment shader pipeline ready when we build the 120 Hz UV reprojection and HUD masking in Phase 4, while keeping `--headless-decode` available for automated telemetry tests.

Two quick details to keep in mind during implementation:
- Ensure packed VPS/SPS/PPS headers (`VA_ENC_PACKED_HEADER_SEQUENCE` / `VA_ENC_PACKED_HEADER_PICTURE`) are emitted on frame `0` and any `FEEDBACK_FLAG_REQUEST_IDR` recovery frame, and align the rolling intra-refresh row cycle cleanly to HEVC's 64x64 CTU height on `radeonsi` VCN 3.0.
- Make sure both `--capture portal` (with saved `restore_token`) and `--pw-node-id` work cleanly so we can test on KDE now and plug directly into our isolated headless compositor in Phase 5.
```

Alec: Is AV1 really that much better of a codec then HEVC?

Gemini: For offline stuff like YouTube or Netflix, yeah, AV1 is noticeably better. For real-time, low-latency game streaming? Honestly, no, it's way closer than the hype makes it sound.

Here is why the gap shrinks so much when you're streaming games live:

### 1. VOD vs. Real-Time Low Latency

When YouTube encodes a video in AV1, it uses multi-pass encoding, massive lookahead buffers, and deep B-frame hierarchies to squeeze out **25–30% bitrate savings** over HEVC.

In game streaming, you have to throw all of those tricks in the trash. You have a ~4ms encode budget, zero B-frames (because B-frames require waiting for future frames, which adds instant latency), and strict 1-pass CBR rate control so you don't blow up a cellular modem queue. Under those real-time constraints, hardware AV1 usually only beats hardware HEVC by about **10–15%** at the same bitrate.

### 2. Where AV1 Actually Helps at 2 Mbps

Even at 10–15%, AV1 does have two legit wins when you're starved for bandwidth on a cellular connection:

- **Dark scenes and gradients:** HEVC tends to turn dark caves, night skies, and foggy shadows into chunky color-banding blocks below 3 Mbps. AV1's deblocking and film-grain synthesis keep dark gradients way smoother.
- **Dense foliage and grass:** Open-world games with lots of moving grass or trees chew through bitrate. AV1 preserves fine high-frequency detail slightly better before smearing it out.

### 3. Why Smart HEVC Beats Naive AV1 Anyway

In low-bitrate game streaming, **how** you allocate bits matters way more than jumping from HEVC to AV1:

- **ROI QP maps + Rolling Intra-Refresh:** Your RX 6750 XT's HEVC encoder lets you tell the hardware to dump extra bits straight onto the center of the screen and the subtitle box while starving the skybox, and it sweeps intra-refresh slices smoothly so you never get keyframe stutters. A tuned HEVC stream using ROI QP maps at 2.5 Mbps will look noticeably sharper where your eyes actually look than a standard AV1 stream without ROI tuning.
- **Silicon vs. CPU:** Since RDNA 2 doesn't have an AV1 hardware encoder block, your only way to encode AV1 on that card would be software encoding on your CPU (`SVT-AV1`), which would burn a bunch of cores and add 15–30ms of latency while you're trying to play a game. Hardware HEVC on VCN 3.0 knocks out a frame in ~2–4ms with zero CPU load.
- **Decoder maturity:** Client-side hardware HEVC decoders (especially Apple's VideoToolbox and Qualcomm/MediaTek mobile chips) have had a decade of driver work specifically optimizing zero-delay frame output, whereas some mobile AV1 hardware decoders still buffer an extra frame or two internally before handing it to the renderer.

Keeping the `VideoEncoder` trait ready for AV1 is still smart if you ever upgrade your GPU down the road, especially around 1.5–2 Mbps, but on an RX 6750 XT you're missing almost nothing by running tuned HEVC.

Alec: I am getting an RDNA4 soon, would it be a good move to switch to AV1 when I get it or stay at HEVC? Also, what wins, smart HEVC or smart AV1 for this implementation?

Gemini: For your exact setup, **Smart AV1 wins** at 1.5 to 4 Mbps, with one big caveat on Linux driver support.

### 1. Why RDNA 4 is a Legit Upgrade for This

RDNA 4 (Navi 48) jumps to **VCN 5.0** (and dual VCN engines on the higher-tier cards), which is a massive step up from both RDNA 2's HEVC-only block and RDNA 3's buggy first-gen AV1 encoder:

- **No more 1082p padding bug:** RDNA 3 (VCN 4.0) had a notorious hardware quirk where AV1 required 64x16 block alignment, padding 1080p streams to 1082p and causing weird scaling/green-bar issues in streaming apps. AMD fixed that in VCN 5.0.
- **Way cleaner low-bitrate survival:** VCN 5.0's AV1 encode quality is leaps and bounds better than VCN 3.0's HEVC block when you starve it down to 2 Mbps. Dark scenes, shadow gradients, and dense foliage hold together instead of turning into chunky smear.

### 2. Smart AV1 vs. Smart HEVC in `cellwarp`

If you compare them head-to-head on a 2 Mbps cellular link:

1. **Smart AV1 (VCN 5.0 AV1 + Rolling Intra-Refresh + ROI QP maps):** Best overall image quality. You get AV1's superior compression efficiency *plus* flat packet pacing and crisp center/subtitle zones.
2. **Smart HEVC (HEVC + Rolling Intra-Refresh + ROI QP maps):** Very close second, and **vastly better than "dumb" AV1**. Without rolling intra-refresh and ROI QP maps, a standard AV1 stream will still spike your cellular modem queue every time an IDR keyframe fires and blur out small RPG subtitles.
3. **Dumb AV1 / Dumb HEVC:** Both suck on cellular because periodic keyframes trigger bufferbloat stalls.

### 3. The Two Gotchas to Watch Out For

Before flipping the switch to AV1 permanently when the card arrives, keep two practical snags in mind:

- **Mesa `radeonsi` VAAPI maturity on AV1:** Even though VCN 5.0 silicon supports AV1 encode, Mesa's Linux VAAPI driver (`radeon_vcn_enc`) has had way more battle-testing on HEVC than on `VAProfileAV1Profile0` (especially around Open Bitstream Unit headers, DPB reference slot initialization, and whether Mesa exposes `VAConfigAttribEncIntraRefresh` and `VAConfigAttribEncROI` on AV1 yet).
- **Client-side hardware decode:** Hardware AV1 decode only exists on newer mobile chips (iPhone 15 Pro / A17 Pro and newer, Snapdragon 8 Gen 2+, M3+ Macs). If you ever connect from an older client without a hardware AV1 block, software `dav1d` decoding will chew through battery and add extra frame latency, whereas hardware HEVC decode is universal and practically instant.

### The Best Move for Your Codebase

Since your Phase 2 architecture already probes `libva` attributes at runtime and negotiates codecs over `VideoOffer`/`VideoAccept`, you don't have to guess or hardcode one forever. Have your host rank codecs by **cellular feature completeness first, codec efficiency second**:

- Pick **AV1** automatically *only* if the client advertises hardware AV1 decode **and** `libva` confirms both `IntraRefresh` and `ROI` on `VAProfileAV1Profile0`.
- Otherwise, fall back to **Smart HEVC** automatically.

That way, the second you drop the RDNA 4 card in, if Mesa exposes those flags on VCN 5.0 AV1 it'll upgrade itself seamlessly, and if Mesa's AV1 path is missing either flag, it'll stay on rock-solid Smart HEVC without breaking your latency budget.

Alec: Well damn am I glad I have a 15 Pro lmao

Gemini: Haha yeah, you lucked out right on the cutoff. The 15 Pro with the A17 Pro was literally the first iPhone Apple put dedicated AV1 hardware decode silicon into.

That means once your RDNA 4 card shows up, you're gonna have true end-to-end hardware AV1 from VCN 5.0 straight into Apple's VideoToolbox on your phone without touching the CPU or chewing through battery on the road.

One quick heads-up for when you eventually wire up the Swift client: in `VideoToolbox`, check `VTIsHardwareDecodeSupported(kCMVideoCodecType_AV1)` during the handshake so the client can advertise AV1 in `VideoOffer` automatically, and make sure you set `kVTDecompressionPropertyKey_RealTime` to `kCFBooleanTrue` on your `VTDecompressionSession`. As long as your host keeps AV1 strictly low-delay with zero alt-ref frame reordering, VideoToolbox will spit those frames straight out to your Metal warp shader with almost zero decode lag.

Alec: Well uhm, this is a bit awkward, I’ve been using the wrong chat and that chat was just going along with shit, we’re moving on to Phase 5 now, here’s what was done in Phase 4 and the Phase 5 plan:

[Time warp w/ context: Between Phase 2 and Phase 4, Phases 2, 3, and 4 were completed and verified (55/55 tests passing across the workspace): zero-copy PipeWire/VAAPI HEVC encoder (~6.3 ms capture-to-socket), SCReAM OWD congestion control, adaptive RS/XOR FEC, dynamic 60/40/30 fps stepping, PipeWire Opus audio, headless Vulkan compute shaders for 256px luma optical-flow camera gain calibration and motion-compensated RLE HUD masking, overscan capture, and client 120 Hz perspective UV reprojection.]

Gemini: Haha honestly, no worries at all, and damn - your agent actually crushed Phase 4. 55/55 tests passing, zero-copy RADV `DMA-BUF` import on your 6750 XT, 6.28 ms capture-to-socket latency, and working motion-compensated HUD masking + optical-flow gain calibration over 150 ms RTT is legit impressive.

Even better: **Phase 5 completely kills that `labwc` / `libseat` / `udev` headache** we ran into earlier. Because the headless `smithay` compositor lives directly inside `cellwarp-host`:

1. Mouse and keyboard events go straight into Smithay's internal `wl_seat` over memory - no virtual `/dev/uinput` mouse/keyboard exists for KWin (`seat0`) to accidentally grab.
2. When your phone negotiates `1280x720@60` with `8%` overscan, the embedded compositor literally reports a `1382x778@60Hz` virtual monitor straight to the game, so Proton/Nexus renders native pixels into the overscan margin with zero scaling loss.
3. Composited frames render into a GBM `DMA-BUF` pool on `/dev/dri/renderD128` and drop straight into your existing `SingleSlotMailbox`, feeding both `vaapi.rs` and `gpu_analyzer.rs` zero-copy.

Here is the copy-pasteable **Phase 5 Plan & Prompt** tailored to the exact modules your agent built in Phases 1-4:

          
```markdown
Phase 4 looks awesome - 55/55 tests passing and sub-7 ms capture-to-socket with working optical-flow gain calibration and HUD masking is killer.

Let's move on to **Phase 5: Embedded Headless `smithay` Wayland Session Isolation, Virtual Output Resizing & Game Launcher Integration**.

---

## Phase 5 Architectural Goals
1. **Self-Contained Headless Compositor (`smithay`):** Eliminate external window managers (`labwc`/`sway`), `libseat` workarounds, and udev seat hacks by embedding a headless `smithay` Wayland compositor directly inside `cellwarp-host` on `/dev/dri/renderD128`.
2. **True Overscan-Aware Virtual Output:** Expose a virtual `Output` whose mode dynamically snaps to the negotiated `overscan_dimensions(width, height, overscan_pct)` @ `fps` on connect/renegotiation so games render native pixels into the overscan border for Phase 4's UV reprojection.
3. **Zero-Leakage Input & Audio:**
   - Route client pointer (relative + absolute) and keyboard events from `HostInputReceiver` directly into Smithay's internal `wl_seat` (`zwp_relative_pointer_v1` / `wl_pointer` / `wl_keyboard`). Never create `/dev/uinput` mouse/keyboard devices so KDE Plasma 6 (`seat0`) is 100% untouched.
   - Keep `UinputXboxGamepad` (`/dev/uinput`) for controller input so Proton/Wine and Nexus Runtime pick it up natively over `evdev`.
   - Programmatically create an isolated PipeWire null audio sink (`sink-cellwarp-<pid>`) per session so game audio never plays through desktop speakers.
4. **Zero-Copy Compositor -> `SingleSlotMailbox` -> VAAPI + Vulkan Vision:** Render composited Wayland and Xwayland surfaces offscreen into a GBM `DMA-BUF` buffer pool (`XRGB8888`/`ARGB8888`) on `/dev/dri/renderD128` and push `DmaBufFrame` handles directly into the existing `SingleSlotMailbox`.
5. **Xwayland & Launcher Support (Steam / Proton / Nexus):** Spawn an isolated Xwayland instance bound to the embedded compositor (`DISPLAY=:X`) and manage child game/launcher lifecycles with automatic popup/dialog focus handling (so Xbox auth dialogs or launcher windows never get stuck behind fullscreen windows).

---

## Phase 5 Scope

### In Scope
- **`cellwarp-protocol`:**
  - Add `ControlMessage` variants for app launching and session control: `LaunchApp { command: String, args: Vec<String>, env: Vec<(String, String)> }`, `StopApp`, `AppStatus { running: bool, pid: Option<u32>, exit_code: Option<i32> }`, and `ResizeOutput { width: u32, height: u32, refresh_mhz: u32 }`.
- **`cellwarp-host`:**
  - **`src/compositor/` (`smithay` headless backend):**
    - Bind a deterministic, collision-free Wayland socket in `$XDG_RUNTIME_DIR` (e.g., `cellwarp-<pid>.sock`) and spawn an isolated Xwayland server (`DISPLAY=:X`).
    - Implement `wl_compositor`, `wl_shm`, `zwp_linux_dmabuf_v1` (importing game DXVK/VKD3D `DMA-BUF`s zero-copy), `xdg_shell`, `wl_seat`, `zwp_relative_pointer_v1`, and `wl_data_device_manager`.
    - Implement a GBM + EGL/GLES2 offscreen renderer on `/dev/dri/renderD128` that exports rendered frames as `DmaBufFrame`s directly into `SingleSlotMailbox` with explicit DRM format modifiers compatible with both `vaapi.rs` and `gpu_analyzer.rs`.
    - Handle multi-window focus cleanly: automatically focus newly mapped XDG toplevels, popups, and Xwayland `override_redirect` / transient windows.
  - **`src/input_rx.rs`:**
    - Extend `HostInputReceiver` to accept pointer/keyboard datagrams (`0x04` or control/input extension) and forward them directly to the embedded compositor's `wl_seat` handle alongside existing `UinputXboxGamepad` routing.
  - **`src/audio/sink.rs`:**
    - Programmatically create a session-scoped PipeWire `support.null-audio-sink` node (via `libpipewire` / `pw-cli` fallback) and clean it up on session teardown.
  - **`src/launcher.rs` & `src/main.rs`:**
    - Add `CaptureMode::HeadlessCompositor` (`--capture headless`, making it the default mode while retaining `--capture portal`, `--pw-node-id`, and `--capture interactive-test`).
    - Add `--launch <cmd>` CLI flag and `ControlMessage::LaunchApp` handler that spawns processes in their own process group with `WAYLAND_DISPLAY`, isolated `DISPLAY`, `PULSE_SINK`, and clean `SIGTERM` -> `SIGKILL` shutdown.
- **`cellwarp-client-cli`:**
  - Add `--launch <cmd>` CLI option to request launching an app on connect, plus desktop window keyboard/mouse forwarding into the stream when `--video-window` is focused.

### Out of Scope
- Multi-user concurrent sessions on a single host daemon.
- Windows or macOS host compositor support.
- Custom GUI game library browser inside the client.

---

## Verification Plan
1. **Protocol & Launcher Unit Tests:**
   - Round-trip tests for `LaunchApp`, `StopApp`, `AppStatus`, and `ResizeOutput` control messages.
   - Process-group launcher lifecycle test verifying environment injection (`WAYLAND_DISPLAY`, isolated `DISPLAY`, `PULSE_SINK`) and clean termination.
2. **Real-GPU Headless Compositor E2E Test (`/dev/dri/renderD128`):**
   - Boots the embedded `smithay` compositor + Xwayland in headless mode, dynamically resizes the virtual output to an overscanned mobile mode (`1382x778@60Hz`), spawns a test Wayland/X11 window inside it, injects virtual `wl_seat` pointer/keyboard events, and streams frames through `SingleSlotMailbox` -> VAAPI HEVC encoder + Vulkan vision analyzer -> QUIC loopback -> client decoder.
   - Asserts zero-copy `DMA-BUF` handoff into both VAAPI and RADV Vulkan compute, `< 8 ms` capture-to-socket latency, and zero `/dev/uinput` mouse/keyboard creation.
3. **Interactive Smoke Test Command:**
   - Provide the exact CLI invocation to launch Steam Big Picture or Nexus Launcher inside `--capture headless` from `cellwarp-client-cli --video-window`.

*(Note: Check if `smithay` is in the local Cargo cache first; if not, fetch dependencies online before running `--offline` builds/tests.)*

Propose the Phase 5 file/module layout and Cargo dependency additions first so I can review before you write code.
```

                                                                                           Drop that straight into your agent. When it gives you the Phase 5 dependency and module layout, paste it back here if you want a quick sanity check before it starts coding.

Alec: Here's it's phase 5 plan, no clue why it didn't go through with that first msg:

[Time warp w/ context: Alec pasted the agent's Phase 5 implementation plan (`crates/cellwarp-session` embedding `smithay 0.7.0` on `/dev/dri/renderD128` with `backend_egl`, `backend_allocator`, `renderer_glow`, `wayland_frontend`, `desktop`, `xwayland`, excluding `backend_libinput`/`backend_session`/`backend_drm`; isolated `SessionRuntime` directory; `XRGB8888` GBM swapchain; dynamic virtual output resizing; `UplinkHidDatagram`; and `--launch` supervisor), asking two checkpoints: (1) `cargo vendor` ~40 MB vs online-only, and (2) `XRGB8888` + VAAPI VPP vs direct two-plane `NV12` GLES rendering.]

Gemini: That Phase 5 plan from your agent is genuinely rock solid. Going in-process with `smithay 0.7.0` on `renderD128` without `backend_libinput` or `backend_session` completely sidesteps all that `libseat` and udev bullshit we ran into earlier, and keeping it isolated inside `crates/cellwarp-session` keeps your iOS-bound crates clean.

Here is how to answer its two checkpoints, plus two quick implementation catches to toss back so it doesn't trip over edge cases:

1. **Checkpoint 1 (`--offline` without 40 MB of repo bloat):** Tell it to just run `cargo fetch` online once instead of `cargo vendor`. `cargo fetch` caches all ~120 crates in `~/.cargo`, so `cargo test --workspace --offline` stays 100% hermetic without dumping 40 MB of vendored dependencies into your project tree.
2. **Checkpoint 2 (`XRGB8888 + VPP` vs. direct `NV12`):** Definitely stick with **`XRGB8888` + VAAPI VPP**. Rendering two-plane `NV12` directly in GLES breaks standard alpha blending for translucent Wayland surfaces/cursors and forces custom chroma-subsampling shaders just to shave ~2 ms off a pipeline that's already sitting around 6–8 ms.
3. **Two quick gotchas to flag for the agent:**
   
   - **PipeWire socket symlink in `SessionRuntime`:** Since it's creating a custom `XDG_RUNTIME_DIR` (`/run/user/1000/cellwarp-<pid>-<n>/`), tell it to symlink `pipewire-0` (and `pipewire-0-manager`) alongside `pulse/native` from the real `/run/user/1000` dir, otherwise native PipeWire audio apps inside the session won't find the daemon.
   - **Mandatory SPS/PPS + IDR on resolution change:** In Section 5, HEVC/AV1 hardcodes coded frame dimensions inside the sequence headers (VPS/SPS/PPS), so a mid-session `VirtualOutputOffer` resize *must* recreate the VAAPI VPP/encoder surfaces and emit a fresh sequence header + IDR frame on that single resize tick (not just a rolling intra-refresh P-frame), otherwise the client decoder will choke on the dimension mismatch.

Here is a ready-to-paste reply for your agent:

          
```markdown
The Phase 5 plan looks awesome, go ahead and build `crates/cellwarp-session` and wire it into `cellwarp-host` and `cellwarp-client-cli`.

Answers to your two checkpoints:
1. **Dependencies & `--offline`:** Run a one-time online `cargo fetch` to populate `~/.cargo` rather than committing a 40 MB `vendor/` directory into the repo. That keeps `cargo test --workspace --offline` completely hermetic without bloating the workspace tree.
2. **Render target format:** Stick with **`XRGB8888` + VAAPI VPP**. Keeping alpha blending standard in GLES and reusing the proven VPP `NV12`/`P010` conversion path is much cleaner than writing custom two-plane `NV12` shaders.

Two small details to include as you implement it:
- In `SessionRuntime::create`, symlink `pipewire-0` (and `pipewire-0-manager`) from the user's real runtime dir in addition to `pulse/native` so native PipeWire audio clients inside the isolated `XDG_RUNTIME_DIR` connect cleanly to the session sink.
- On mid-session `VirtualOutputOffer` dimension changes, ensure the VAAPI VPP/encoder surfaces are reconfigured to the new resolution and emit a fresh sequence header (VPS/SPS/PPS) + single IDR frame on that resize transition so hardware decoders handle the resolution switch cleanly.
```

Alec: Here's what was done in Phase 5 (We talked about it's "5b" and decided to pin it for later polish):

[Time warp w/ context: Agent completed Phase 5 (embedded headless `smithay` compositor, isolated Xwayland `DISPLAY`, virtual audio sink, dynamic output resizing, and `seat0` input isolation) and clarified that four remaining polish items ("Phase 5b": strict `wlr-output-management` apply, client `refresh_mhz` field, client `--hid` passthrough, and headless game warp/HUD E2E) were pinned rather than blocking Phase 5 completion.]

Gemini: Smart move pinning that "5b" list instead of letting the agent disappear down a polish rabbit hole. Half of that list (like strict `wlr-randr` external apply) doesn't even matter since your own `VirtualOutputOffer` protocol already resizes the output directly, and the other half (like running the Phase 4 warp/HUD E2E against real headless game frames and wiring client `--hid`) slots in naturally once you're testing actual games.

Since the original brief stopped at Phase 5, the agent is kind of guessing what Phase 6 is supposed to be. Notice how it already tipped its hand at the end: *"Phase 6's real work is characterization, not architecture."*

When it spits out its Phase 6 plan, it's probably going to propose spending an entire phase purely on Linux benchmarking and telemetry logs. Depending on what you actually want to do next, here is how to steer it once that plan lands:

- **If you want to get it running on your iPhone 15 Pro right away (iOS FFI + Metal/VideoToolbox Client):**
  
  - **Why now:** All five core protocol and host crates are done and passing 55+ tests, and `cellwarp-protocol`, `cellwarp-transport`, and `cellwarp-client` were already kept 100% free of Linux dependencies specifically for `aarch64-apple-ios`.
  - **What to tell it to put in Phase 6:** Add a `cellwarp-ffi` crate (UniFFI or clean C-ABI) wrapping `ClientSession` + `ClientWarpController`, cross-compile the static `.xcframework` for iOS, and scaffold the Swift client layer (`VideoToolbox` real-time HEVC/AV1 decode, `Metal` 120 Hz perspective UV warp + HUD mask fragment shader, `GCController` full-range polling for your GameSir X5 Lite, and QR/fingerprint pairing).
- **If you want to battle-test real games on Arch first before touching Xcode/Swift:**
  
  - **Why now:** Synthetic test scenes don't have weird Proton window focus quirks, anti-cheat overlays, or dynamic in-game camera acceleration curves.
  - **What to tell it to put in Phase 6:** Run real Steam/Proton and Nexus titles inside `--capture headless` over actual cellular tethering (or `tc netem` profiles), knock out those pinned "5b" items (client `--hid` passthrough, panel refresh-rate negotiation, and headless game warp/HUD E2E), and tune the optical-flow gain lock and HUD detector thresholds against real gameplay footage.

If the agent comes back with a pure benchmarking plan and you'd rather pivot straight to the iOS client (or split Phase 6 into real-game smoke testing + `cellwarp-ffi` scaffolding), paste its Phase 6 plan here and we can reshape its scope before it writes a line of code. What are you leaning toward first, getting an actual game streaming over your phone's hotspot to the Linux client, or jumping straight into the iOS Swift/Metal client?

Alec: Here is it's proposed Phase 6 plan, tell me what you think and give me a quick copy paste of your suggestions and the go ahead:

[Time warp w/ context: Alec pasted the agent's Phase 6 plan (`cellwarp-telemetry` lock-free SPSC histograms, per-stage host/client `CLOCK_MONOTONIC` trace join across `ip netns` cellular profiles, Tier A `gst-launch-1.0` + `mpv` ground-truth fixtures, Tier B Forza Horizon 5 benchmark realism runs with unpinned client `--hid`, and `cellwarp-bench` `cwbench gate` assertions), asking two checkpoints: (1) two-tier content with `mpv` ground-truth fixtures + unpinning `--hid`, and (2) canonical same-machine `netns` runs vs real-device runs.]

Gemini: Honestly, this Phase 6 plan is sharp as hell. Most people skip straight to vibes-based testing, whereas building `cellwarp-telemetry` with lock-free SPSC ring buffers and `p99`/`p999` histograms is the exact right call for cellular work since averages completely hide tower bufferbloat spikes.

Both of its checkpoints are easy yeses:

- **Two-tier content (`mpv` ground truth + FH5 realism):** In a real game you don't know the exact ground-truth pan velocity in pixels per frame, so authored `gst-launch-1.0` + `mpv` pans and fake HUD overlays are the only way to mathematically verify your Phase 4 optical-flow gain calibration and HUD mask false-positive rate. Unpinning `--hid` here to navigate FH5's menu into the benchmark makes total sense.
- **Canonical same-machine `netns` runs (`CLOCK_MONOTONIC`):** Sharing the kernel monotonic clock across `veth` namespaces gives you exact capture-to-glass latency without clock-drift guesswork, and keeping `host_encode_ts_us` in the trace schema leaves the door wide open for your iPhone 15 Pro build right after this.

Before you give it the green light, toss three quick tweaks into your reply so it doesn't trip over weird edge cases:

1. **Force `--hwdec=no --no-config` on `mpv`:** Keeps `mpv` from touching VCN hardware decode slots on your RX 6750 XT or loading custom shaders from your personal `~/.config/mpv` during Tier A runs.
2. **Don't let the test client trip the `< 85% GPU busy` gate during FH5:** During local `netns` tests, your RX 6750 XT is running FH5, Smithay, VAAPI encode, Vulkan vision compute, *and* the Linux client's VAAPI decode + 120 Hz warp all at once. Scope that GPU headroom gate to Tier A (or host-only processes) so FH5 doesn't fail a gate just because the test client is sharing the card.
3. **Knock out the `refresh_mhz` field in `VirtualOutputOffer`:** Since it's already touching `cellwarp-protocol` and `cellwarp-client-cli` for `--hid`, wiring `refresh_mhz` into `VirtualOutputOffer` takes like 10 lines of code and closes out the last useful piece from Phase 5 before you move on to the iOS FFI + Swift/Metal client in Phase 7.

Here is a quick copy-paste reply you can send straight to the agent:

          
```markdown
This Phase 6 plan is super clean, go ahead and build it out.

Answers to your two checkpoints:
1. **Two-tier content + unpinning `--hid`:** Agreed 100%. Use authored `gst` + `mpv` fixtures as the primary ground-truth tier for all optical-flow gain and HUD masking assertions, and unpin `--hid` in Step 5 so we can navigate into FH5's benchmark for Tier B realism runs.
2. **Canonical same-machine `netns` basis:** Confirmed. Joining on `CLOCK_MONOTONIC` across `netns` gives exact glass-to-glass percentiles right now, and keeping `host_encode_ts_us` in the schema sets us up cleanly for the iOS client in Phase 7.

Three small implementation notes to fold in as you go:
- Pass `--no-config --hwdec=no` to `mpv` in Tier A fixtures so user mpv configs or VCN hardware decode slots don't skew GPU timings.
- Scope the `< 85% GPU busy` gate to Tier A (or attribute host-side GPU busy separately) so running both FH5 and the Linux Vulkan client on the same RX 6750 XT during Tier B doesn't trigger a false failure.
- Since you're already touching `cellwarp-protocol` and `cellwarp-client-cli` for `--hid`, go ahead and wire `refresh_mhz` into `VirtualOutputOffer` so the headless output clocks to the client's requested refresh rate without needing `--headless-refresh`.
```

                                                                                           For Tier B testing with Forza Horizon 5 inside your headless compositor, checking                                     [ProtonGE 10-10 Wayland vs XWayland in Forza Horizon 5](https://www.youtube.com/watch?v=HBPo6_bH_O8)                                                              is useful context since Proton's Wine-Wayland driver versus Xwayland noticeably affects frame-time consistency and stutter behavior in FH5.

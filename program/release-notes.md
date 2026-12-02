## justOnMac v0.4.0: faster starts and closes, smoother battles

To update, run justOnMac again with either install option. It downloads the updates, then closes Steam to install them.

| Measured on one M5 Pro | v0.3.0 | v0.4.0 |
|---|---|---|
| Start (Play → first frame) | 10.2 s | **3.6 s** |
| Close after quitting in the game | 33.6 s | **2.5 s** |
| Close with Stop in Steam | 2.7 s | **2.0 s** |
| 1% low FPS in the opening battle | 65 FPS | **103–110 FPS** |

- **Faster launcher:** skips Bridgeplay's setup steps when nothing has changed. If anything has changed, Bridgeplay does all of its usual steps.
- **VSync off:** with VSync on, any frame that misses the display's refresh waits for the next one, so busy scenes drop towards 60 FPS. The launcher turns VSync off in Bridgeplay, and once in the game. The screen may tear a little. You can turn VSync back on in the game's options. If you want more headroom, lowering global illumination, reflections, ambient occlusion and water detail added about 5 FPS in our tests.
- **Bridgeplay 0.7.74:** fixes a hang when two of the game's render threads start the performance overlay at the same time. In our tests, the older version sometimes got stuck before the game's first frame in the same place.
- **Clearer setup:** it only lists the changes it will make.
- **Developer tools:** `tools/load-times.py` measures load times, and `tools/fps.py` measures 1% low FPS.

The FPS range is from six runs of the game's opening battle, which plays the same way every time, without counting the first 3 seconds of loading. Steam waits about 2 seconds after the game ends before it says the game has closed.

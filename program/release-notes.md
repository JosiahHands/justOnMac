## justOnMac v0.4.1: about 40% less CPU

To update, run justOnMac again with either install option. It downloads the updates, then closes Steam to install them.

| High graphics, measured on one M5 Pro with a 120 Hz display | v0.4.0 | v0.4.1 |
|---|---|---|
| CPU use in the opening | 4.55 cores | **2.69 cores** |
| CPU energy | 14.4 W | **7.1 W** |
| Average FPS | 221 | 120 |
| 1% low FPS | 100–103 | 80–91 |

- **Frame limit:** with VSync off, the game drew about 220 FPS on a 120 Hz display, and each frame the display couldn't show cost as much CPU as one it showed. The launcher now sets Bridgeplay's frame limit to the display's refresh rate, which about halved the CPU's energy use. The 1% low FPS is lower with the limit, as the table shows. To turn the limit off, add `BRIDGEPLAY_FPS_LIMIT_OFF=1 %command%` to the game's launch options in Steam, or choose another limit in Bridgeplay's in-game sidebar. A limit you've chosen yourself is kept.
- **Sidebar picks:** a frame limit or other pick in Bridgeplay's in-game sidebar now always applies at the next start, even before Steam has saved it.

The numbers are from the in-engine part of the game's opening, the cutscene on the plane and the battle on its wing, from 2 runs of v0.4.0 and 3 of v0.4.1 (1% low from 4 and 5 runs). CPU use counts every process in the game's Wine. Both were measured on Bridgeplay's full start, so the launcher's faster start, which used 2.4–2.5 cores, isn't counted.

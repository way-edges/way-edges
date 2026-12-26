# Device switching in the audio slider

![The output slider switches devices in place, then shows the centered percentage during a volume drag.](./preview.gif)

Open [prototype.html](./prototype.html) locally in a browser. It uses sample devices and the project's `WayEdges-Slide` font. The prototype runs offline and never accesses system audio.

## Interaction

- **Reveal:** Move the pointer to the top edge. The slider grows from a 9 px strip to 40 px. The example uses two 320 px sliders, green for output and purple for input.
- **Switch:** Hover over the speaker or microphone icon to see the cycle arrows. Click to move to the next device. Its name rolls into place, the marks under the name show its position, and the fill reflects its saved volume. Input and output switch independently. Switching away from a muted microphone keeps the next microphone muted.
- **Adjust:** Click the track, drag horizontally, or scroll. The name fades and the percentage moves to the center until adjustment stops. A horizontal drag starting on the icon still uses the full track, including 0%.
- **Mute or pin:** Right-click to toggle mute. Middle-click to keep the slider open after the pointer leaves.

Both sliders start open for comparison. Move the pointer away after hovering, or press `Esc`, to see the collapsed state. Press `R` to reset the demo.

## Questions for implementation

The demo cycles between two devices per direction. Is cycling still comfortable with three or more? For a slider configured with an explicit `device`, should the switch action be disabled? The prototype models only sliders that follow the system default.

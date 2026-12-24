# Window space: movable views and layout from YAML (spec)

**Status:** proposal, not implemented. Used by the [timeline views](timeline-ui-spec.md); useful for plain logs too.

## Summary

The window space decides **where** a view is: tab, row, position and size. A view decides **what** is inside: a log, a timeline, supply controls. YAML gives the starting layout; people move and resize views in the browser.

Today panes can be swapped, added, removed and resized side by side, at most three in a tab. Rows, moving by dragging and remembered sizes are new.

## Configuration

```yaml
ui:
  tabs:
    - title: Debug
      rows:
        - { views: [power_view], height: 40 }
        - { views: [dut, modem], widths: [2, 1] }
    - title: Modem
      sources: [modem_raw]        # short form: one row
```

- A view is the id of a source, a merge or a timeline.
- A tab has either `sources` or `rows`. `sources: [a, b]` means one row with `a` and `b`, as today.
- A tab has 1 to 4 rows and a row has 1 to 3 views.
- `height` is a percentage of the tab, 10 to 90. Rows without it share the rest equally; at least 10 per row must remain. If every row has a height, they are scaled to fill the tab.
- `widths` are proportions, one positive number per view. Without it, views are equally wide.
- With `rows`, a view may appear only once in the whole configuration. A timeline may always appear only once. Existing files that list a source in several `sources` tabs keep working as before.
- Mistakes are refused at start, with the location, such as `ui.tabs[0].rows[1].widths`.

## Moving and resizing

| Action | Result |
| --- | --- |
| Drag a view by its title bar | A marker shows where it will land: left or right of a view, a new row above or below, or another tab |
| Drop on a tab button | The view becomes a new last row there |
| Move menu in the title bar | Left, right, up, down, new row above, new row below, another tab. The same moves without a mouse |
| Up and Down in the menu | The view moves into the row above or below, beside the views there. Disabled when that row is full |
| Drag between two views or rows | Changes their sizes; only the two neighbours change |
| Double-click between them | Equal sizes |
| Escape while dragging | Nothing changes |

- A full row or tab does not show a marker, and the menu entry is disabled.
- An empty row disappears. The last view of a tab cannot be moved away.
- A view is at least 120 px wide and 80 px high.
- Clicking a button or selecting text in a title bar never starts a move. A move starts after 5 px.
- Moving never reloads a view: scroll position, filter, selection, zoom and typed text stay.
- Adding, removing and swapping views keep working. Both are entries in the same layout, not a second mechanism.

## Saving

- The browser remembers positions and sizes for this configuration. If the views or tabs in YAML change, the saved layout is ignored and the YAML applies.
- **Reset layout** returns to the YAML.
- **Copy layout as YAML** copies the `ui.tabs` part of the present layout, so it can be pasted into the configuration. embed-log never changes the file itself.
- Layouts saved by earlier versions are ignored without an error.

## What a view gets

```js
{ id, kind, title, element,
  resized(width, height),   // after a size change, at most once per frame
  shown(visible) }          // a hidden view does no drawing work
```

The window space creates the frame, the title bar and the move menu. It never checks what kind of view it holds: a power view follows the same rules as a log. Everything inside the frame, including buttons a view adds to its title bar, belongs to the view and is written for that view.

Not included: floating windows, free nesting of rows and columns, and describing the inside of a view in YAML.

## Small screens and other clients

- Below 760 px, views are stacked in layout order, with a fixed usable height, and are moved with the menu only. The saved layout is not changed.
- **Unwrap** still shows one view per tab. Layout changes are disabled there.
- The exported report starts with the layout from YAML. Views can be moved in it, but nothing is saved.
- The terminal UI receives the views of a tab in order and shows them as today; it skips timelines.

## Interface for tests

- Frame: `.view[data-view=ID]` with `.view-title`, `.view-move` and `.view-close`. A log keeps its `#pane-ID`. The entry that adds a closed view to the present tab: `[data-add-view=ID]`.
- Row: `.layout-row[data-row=N]`. Handles: `.splitter` between views, `.row-splitter` between rows; both can be focused and moved with arrow keys.
- Drop marker: `.drop-marker[data-place=left|right|above|below|tab]`.
- `#layout-reset`, `#layout-copy`.
- `window.__embedLogLayout.get()` returns `[{"title", "rows": [{"height", "views": [ID], "widths": [N]}]}]`, with heights in percent and widths scaled so that they add up to 100.
- The `config` message to the browser gets `rows` per tab in that form. `panes` stays and holds the sources and merges in order.

## Acceptance criteria

1. Every existing configuration gives the same layout as before.
2. The same view can be placed above, beside or in its own tab by changing only YAML.
3. Every move in the table works with the mouse and with the menu, and survives a reload.
4. Moving a log keeps its lines, filter, scroll position and selection while new lines arrive.
5. Copied YAML, loaded in a new browser, gives the same layout.
6. A damaged saved layout never prevents the page from loading.
7. The report shows the YAML layout without a server.
8. Dragging stays above 30 frames per second with three logs that receive 1000 lines per second in total.

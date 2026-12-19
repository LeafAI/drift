# Drift Web workspace UI

Use the primitives in `crates/drift-web/ui/src/view/WorkspaceUI.tsx`. The workspace root loads `src/workspace.css` through `app.css`. Keep controls scoped to the workspace and shared dialogs. Chat, approvals, navigation and device settings retain their own presentation.

## Page actions

Mount one WorkspaceShell inside the workspace page. Supply either the shell action prop for a parent-owned operation or a single PageAction in the child panel. PageAction renders into the header when mounted and remains inline without a target, including static rendering. Keep its handler, loading state and permission checks with the panel. Omit the action when there is no meaningful command.

```tsx
<WorkspaceShell title="Sessions" action={
  <Button variant="primary" onClick={() => onNewSession()}>+ New session</Button>
}>
  <SessionsPanel {...sessionProps} />
</WorkspaceShell>

// Inside a panel whose handler only updates local preview state
<PageAction preview onClick={openCreate}>+ New schedule</PageAction>
```

Only Sessions gets the generic New session header. Keep the sidebar shortcut and scoped project actions. Preview badges remain until the corresponding operation has server-side verification. Overview requests fresh session, provider, project, timer and inventory data. Its time is not a guarantee that every individual data source is fresh. Batch 05 owns per-source freshness.

## Patterns

```tsx
<Section title="Sessions" note={countLabel}>
  <Toolbar>
    <Field name="query" type="search" label="Search sessions"
      value={query} onChange={e => setQuery(e.target.value)} />
    <Select name="sort" label="Sort sessions" value={sort}
      onChange={e => setSort(e.target.value)}>
      <option value="recent">Recent activity</option>
      <option value="title">Title</option>
    </Select>
    <Segments label="Session status">
      {filters.map(f => <button key={f} type="button" aria-pressed={filter === f}
        onClick={() => setFilter(f)}>{f}</button>)}
    </Segments>
    <Button busy={loading} onClick={refresh}>Refresh</Button>
  </Toolbar>
  {stale && <Notice>Refresh failed. Showing saved data.</Notice>}
  {!loading && !rows.length && <EmptyState>No sessions match.</EmptyState>}
</Section>

<IconButton compact label="Close details" onClick={close}>×</IconButton>
<RowActions label={actionsLabel}>
  <Button compact onClick={rename}>Rename</Button>
  <Button compact danger onClick={confirmDelete}>Delete</Button>
</RowActions>

{open && <WorkspaceDialog label="Edit profile" busy={saving} onDismiss={close}>
  <h3>Edit profile</h3>
  <Field name="display-name" label="Display name" data-initial-focus />
  <Toolbar>
    <Button onClick={close} disabled={saving}>Cancel</Button>
    <Button variant="primary" busy={saving} onClick={save}>Save</Button>
  </Toolbar>
</WorkspaceDialog>}
```

Use a visible label wherever the context is unclear. Button defaults to type button. Use type submit inside a form when intended. A dialog accepts label or labelledBy. Mount it only while open. Escape and backdrop dismissal respect busy. Disable explicit close controls while saving. The native popover is a disclosure of ordinary buttons with Tab order, light dismissal and Escape. Keep destructive confirmation in the action handler.

## Selector migration

- Primary, secondary and soft-action buttons, toolbar fields and segments now use scoped rules in workspace.css. The previous app.css button declarations, narrow padding overrides and project action margin rule were removed. Color and size are independent.
- Standard controls and filter exteriors use 40px minimum height. Row actions and segment choices use 32px. Use the compact prop outside dense rows. Allow controls to grow when text wraps.
- Workspace grid, session metadata, session actions, checkbox, history, code preview and row hooks now have shared styles. The project metadata column can shrink and wrap. Page-specific layout remains a separate concern.
- Use ws-dialog for shared native dialog framing through WorkspaceDialog. Avoid fixed-height or overflow-hidden ancestors as a way to position action menus. The dialog and popover use the browser top layer.

## Regression checks

Run the UI typecheck and Bun tests plus the embedded Web build. Verify all ten header commands, direct query routes, history, draft retention and theme switching. Measure the rendered controls at 1,026px main width, test 390px and 200% reflow, and navigate with Tab, Space, Enter and Escape. Confirm opening a menu or dialog does not clip it and dismissal restores focus. Search and scroll a 1,308-session fixture without mounting every row.

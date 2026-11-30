import { expect, test } from './fixtures.js';
import { WorkspaceFixture } from './workspace-fixture.js';

test('Default is visible with a discoverable New project control and Ctrl+P remains browser-owned', async ({ page }) => {
  const fixture = new WorkspaceFixture();
  await fixture.start();
  try {
    await page.goto(fixture.origin);
    const defaultProject = page.getByRole('button', { name: 'Default', exact: true });
    await expect(defaultProject).toBeVisible();
    await expect(defaultProject).toHaveAttribute('aria-current', 'true');
    await expect(page.getByRole('button', { name: 'New project' })).toBeVisible();
    const prevented = await page.evaluate(() => {
      const event = new KeyboardEvent('keydown', { key: 'p', ctrlKey: true, bubbles: true, cancelable: true });
      document.dispatchEvent(event);
      return event.defaultPrevented;
    });
    expect(prevented).toBe(false);
    await page.setViewportSize({ width: 390, height: 844 });
    await expect(page.getByLabel('Current project')).toBeVisible();
  } finally { await fixture.stop(); }
});

test('project selection groups tabs and shows attention without switching background work', async ({ page }) => {
  const fixture = new WorkspaceFixture();
  await fixture.start();
  try {
    await page.goto(fixture.url('tabs=2&projects=1'));
    const project = page.getByRole('button', { name: /Fixture project/ });
    const defaultProject = page.getByRole('button', { name: 'Default', exact: true });
    await expect(project).toHaveAttribute('aria-current', 'true');
    await expect(project).toHaveAttribute('data-attention', 'true');
    await expect(page.getByRole('tab', { name: /Fixture tab 1/ })).toBeVisible();
    await expect(page.getByRole('tab', { name: /Build the application shell/ })).toHaveCount(0);
    await defaultProject.click();
    await expect(defaultProject).toHaveAttribute('aria-current', 'true');
    await expect(page.getByRole('tab', { name: /Build the application shell/ })).toBeVisible();
    await expect(page.getByRole('tab', { name: /Fixture tab 1/ })).toHaveCount(0);
    await page.evaluate(() => {
      const testWindow = window as unknown as Window & { __fixture: { store: { get(): { snapshot: { projects?: { selected: string | null }; [key: string]: unknown } | null }; applySnapshot(snapshot: never): void } } };
      const snapshot = testWindow.__fixture.store.get().snapshot!;
      testWindow.__fixture.store.applySnapshot({ ...snapshot, projects: { ...snapshot.projects, selected: 'aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee' } } as never);
    });
    await expect(project).toHaveAttribute('aria-current', 'true');
  } finally { await fixture.stop(); }
});

test('observers can inspect projects but cannot create or select them', async ({ page }) => {
  const fixture = new WorkspaceFixture();
  await fixture.start();
  try {
    await page.goto(fixture.url('role=secondary&tabs=2&projects=1'));
    await expect(page.getByRole('button', { name: /Fixture project/ })).toBeVisible();
    await expect(page.getByRole('button', { name: 'New project' })).toBeDisabled();
    await expect(page.getByRole('button', { name: 'Default', exact: true })).toBeDisabled();
  } finally { await fixture.stop(); }
});

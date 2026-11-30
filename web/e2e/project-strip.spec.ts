import { expect, test } from './fixtures.js';
import { WorkspaceFixture } from './workspace-fixture.js';

test('Default is visible with a discoverable New project control and Ctrl+P remains browser-owned', async ({ page }) => {
  const fixture = new WorkspaceFixture();
  await fixture.start();
  try {
    await page.goto(fixture.origin);
    const nav = page.getByRole('navigation', { name: 'Projects' });
    const defaultProject = nav.getByRole('button', { name: /^Default(?:,|$)/ });
    const compact = page.getByRole('combobox', { name: 'Current project' });
    if (await page.evaluate(() => matchMedia('(max-width: 767px)').matches)) {
      await expect(compact).toHaveValue('');
      await expect(page.locator('.project-compact').getByRole('button', { name: 'New project' })).toBeVisible();
    } else {
      await expect(defaultProject).toBeVisible();
      await expect(defaultProject).toHaveAttribute('aria-current', 'true');
      await expect(nav.getByRole('button', { name: 'New project' })).toBeVisible();
    }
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
    const nav = page.getByRole('navigation', { name: 'Projects' });
    const project = nav.getByRole('button', { name: /^Fixture project/ });
    const defaultProject = nav.getByRole('button', { name: /^Default(?:,|$)/ });
    const compact = page.getByRole('combobox', { name: 'Current project' });
    const narrow = await page.evaluate(() => matchMedia('(max-width: 767px)').matches);
    if (narrow) {
      await expect(compact).toHaveValue('aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee');
      await expect(compact.locator('option[value="aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee"]')).toContainText('1 need attention');
    } else {
      await expect(project).toHaveAttribute('aria-current', 'true');
      await expect(project).toHaveAttribute('data-attention', 'true');
    }
    if (narrow) {
      await expect(page.locator('.current-tab:visible')).toContainText('Fixture tab 1');
    } else {
      await expect(page.getByRole('tab', { name: /Fixture tab 1/ })).toBeVisible();
      await expect(page.getByRole('tab', { name: /Build the application shell/ })).toHaveCount(0);
    }
    if (narrow) {
      await compact.selectOption('');
      await expect(compact).toHaveValue('');
    } else {
      await defaultProject.click();
      await expect(defaultProject).toHaveAttribute('aria-current', 'true');
    }
    if (narrow) {
      await expect(page.locator('.current-tab:visible')).toContainText('Build the application shell');
    } else {
      await expect(page.getByRole('tab', { name: /Build the application shell/ })).toBeVisible();
      await expect(page.getByRole('tab', { name: /Fixture tab 1/ })).toHaveCount(0);
    }
    await page.evaluate(() => {
      const testWindow = window as unknown as Window & { __fixture: { store: { get(): { snapshot: { projects?: { selected: string | null }; [key: string]: unknown } | null }; applySnapshot(snapshot: never): void } } };
      const snapshot = testWindow.__fixture.store.get().snapshot!;
      testWindow.__fixture.store.applySnapshot({ ...snapshot, projects: { ...snapshot.projects, selected: 'aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee' } } as never);
    });
    if (narrow) await expect(compact).toHaveValue('aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee');
    else await expect(project).toHaveAttribute('aria-current', 'true');
  } finally { await fixture.stop(); }
});

test('observers can inspect projects but cannot create or select them', async ({ page }) => {
  const fixture = new WorkspaceFixture();
  await fixture.start();
  try {
    await page.goto(fixture.url('role=secondary&tabs=2&projects=1'));
    if (await page.evaluate(() => matchMedia('(max-width: 767px)').matches)) {
      await expect(page.getByRole('combobox', { name: 'Current project' })).toBeDisabled();
      await expect(page.locator('.project-compact').getByRole('button', { name: 'New project' })).toBeDisabled();
    } else {
      const nav = page.getByRole('navigation', { name: 'Projects' });
      await expect(nav.getByRole('button', { name: /^Fixture project/ })).toBeVisible();
      await expect(nav.getByRole('button', { name: 'New project' })).toBeDisabled();
      await expect(nav.getByRole('button', { name: /^Default(?:,|$)/ })).toBeDisabled();
    }
  } finally { await fixture.stop(); }
});

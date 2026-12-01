// Each case owns a production-component fixture and needs no fixed-port hosted shell.
import { expect, test } from '@playwright/test';
import { WorkspaceFixture } from './workspace-fixture.js';
import type { Page } from '@playwright/test';

async function openDetails(page: Page) {
  if (await page.evaluate(() => matchMedia('(max-width: 767px)').matches)) await page.locator('.project-details-menu > summary').click();
  const trigger = page.getByRole('button', { name: 'Project details: Fixture project', exact: true }).filter({ visible: true });
  await trigger.focus(); await page.keyboard.press('Enter');
  const dialog = page.getByRole('dialog', { name: 'Project details' });
  await expect(dialog.getByLabel('Project name', { exact: true })).toHaveValue('Fixture project');
  return { dialog, trigger };
}

test('project editor keyboard save, status and focus restoration, with no owner actions', async ({ page }) => {
  const fixture = new WorkspaceFixture(); await fixture.start();
  try {
    await page.goto(fixture.url('tabs=2&projects=1'));
    const { dialog, trigger } = await openDetails(page);
    const name = dialog.getByLabel('Project name', { exact: true });
    await expect(name).toBeFocused();
    await name.fill('Draft name');
    await page.keyboard.press('Escape');
    await expect(dialog.getByRole('button', { name: 'Keep editing' })).toBeFocused();
    await page.keyboard.press('Escape'); await expect(name).toBeFocused(); await expect(name).toHaveValue('Draft name');
    await dialog.getByRole('button', { name: 'Cancel', exact: true }).focus(); await page.keyboard.press('Tab');
    await expect(dialog.getByRole('button', { name: 'Close', exact: true })).toBeFocused();
    await name.focus(); await page.keyboard.press('Enter');
    await expect(dialog.getByRole('status')).toHaveText('Project metadata saved.');
    await expect(dialog.getByRole('complementary', { name: 'Owner shell guidance' })).toContainText('awman project approve');
    await expect(dialog.getByRole('button', { name: /approve|delete|config|settings/i })).toHaveCount(0);
    await dialog.getByRole('button', { name: 'Done', exact: true }).click(); await expect(trigger).toBeFocused();
    const requests = await page.evaluate(() => (window as unknown as { __fixture: { sent: { project?: { op: string; candidate?: { config: unknown[] } } }[] } }).__fixture.sent.flatMap(f => f.project ? [f.project] : []));
    expect(requests.map(r => r.op)).toEqual(['editor_open', 'editor_save']);
    expect(requests[1]?.candidate?.config).toEqual([]);
  } finally { await fixture.stop(); }
});

test('stale input and field errors remain announced across desktop and narrow layouts', async ({ page }) => {
  const fixture = new WorkspaceFixture(); await fixture.start();
  try {
    await page.goto(fixture.url('tabs=2&projects=1&editorError=stale'));
    const { dialog } = await openDetails(page);
    await dialog.getByLabel('Project name', { exact: true }).fill('Retained draft');
    await dialog.getByRole('button', { name: 'Save metadata' }).click();
    await expect(dialog.getByRole('alert', { name: 'Project errors' })).toContainText('project changed');
    await expect(dialog.getByRole('alert', { name: 'Project errors' })).toBeFocused();
    await expect(dialog.getByLabel('Project name', { exact: true })).toHaveValue('Retained draft');
    await expect(dialog.getByRole('button', { name: 'Save metadata' })).toBeDisabled();
    await expect(dialog.getByRole('region', { name: 'Latest project details' })).toContainText('/changed/root');
    for (const [width, height] of [[1440, 900], [1280, 720], [1024, 768], [768, 1024], [390, 844], [320, 700]]) {
      await page.setViewportSize({ width: width!, height: height! });
      expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
      const fits = await dialog.evaluate(node => { const r = node.getBoundingClientRect(); return r.left >= 0 && r.right <= innerWidth && node.scrollWidth <= node.clientWidth + 1; });
      expect(fits).toBe(true);
      expect(await page.locator('.shell-app-bar').evaluate(node => node.scrollWidth <= node.clientWidth + 1), 'project navigation and app actions fit the header').toBe(true);
      await expect(dialog.getByLabel('Project name', { exact: true })).toHaveValue('Retained draft');
    }
    await dialog.getByRole('button', { name: 'Keep draft and review against latest' }).click();
    await expect(dialog.getByRole('status')).toHaveText('Changes are ready to save.');
    await dialog.getByRole('button', { name: 'Save metadata' }).click(); await expect(dialog.getByRole('status')).toHaveText('Project metadata saved.');
    await dialog.getByRole('button', { name: 'Done', exact: true }).click();
    await expect(page.locator('.project-compact')).toBeVisible();
    await expect.poll(() => page.evaluate(() => !!document.activeElement?.closest('.project-compact'))).toBe(true);
    await page.goto(fixture.url('tabs=2&projects=1&editorError=validation'));
    const next = await openDetails(page);
    const name = next.dialog.getByLabel('Project name', { exact: true }); await name.fill('Rejected draft');
    await next.dialog.getByRole('button', { name: 'Save metadata' }).click();
    await expect(name).toHaveAttribute('aria-invalid', 'true'); await expect(name).toHaveValue('Rejected draft');
    await expect(next.dialog.locator('#' + await name.getAttribute('aria-describedby'))).toContainText('already in use');
  } finally { await fixture.stop(); }
});

test('unavailable and observer projects expose read-only repair views, with opaque forms and reduced motion', async ({ page }) => {
  const fixture = new WorkspaceFixture(); await fixture.start();
  try {
    await page.emulateMedia({ reducedMotion: 'reduce', colorScheme: 'dark' });
    for (const query of ['repair=1', 'role=secondary']) {
      await page.goto(fixture.url('tabs=2&projects=1&' + query));
      const { dialog } = await openDetails(page);
      await expect(dialog.getByLabel('Project name', { exact: true })).toBeDisabled();
      await expect(dialog.getByText('Use the owner shell to review and approve this project.')).toBeVisible();
      await expect(dialog.getByRole('button', { name: /Save metadata|Preview changes|approve|delete|settings/i })).toHaveCount(0);
      const styles = await dialog.getByLabel('Project name', { exact: true }).evaluate(node => ({ background: getComputedStyle(node).backgroundColor, motion: getComputedStyle(node).transitionDuration }));
      expect(styles.background).toMatch(/^rgb\(/); expect(styles.motion).toBe('0s');
      await dialog.getByRole('button', { name: 'Done', exact: true }).focus(); await page.keyboard.press('Tab'); await expect(dialog.getByRole('button', { name: 'Close', exact: true })).toBeFocused();
    }
  } finally { await fixture.stop(); }
});

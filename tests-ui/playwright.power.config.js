import { defineConfig, devices } from '@playwright/test';

// Locked tests of the window space (test:layout) and the power view (test:power). Every test starts its own program.
export default defineConfig({
  testDir: './power-acceptance',
  timeout: 30_000,
  expect: { timeout: 5_000 },
  workers: 3,
  fullyParallel: true,
  reporter: [['list']],
  outputDir: './test-results/power',
  use: { headless: true, screenshot: 'only-on-failure' },
  projects: [{ name: 'chromium', use: { ...devices['Desktop Chrome'], viewport: { width: 1280, height: 900 } } }],
});

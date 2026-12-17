import { beforeEach, describe, expect, it, mock } from 'bun:test';
import { invoke } from '@tauri-apps/api/core';
import { fireEvent, render, screen, waitFor } from '@testing-library/react';

import { ExportDialog } from './ExportDialog';
import { mocked } from './test/mocked';

// invoke is replaced with a mock in src/test/setup.ts.

function answer(reply: (cmd: string, args?: unknown) => unknown): void {
  mocked(invoke).mockImplementation((async (cmd: string, args?: unknown) => reply(cmd, args)) as typeof invoke);
}

beforeEach(() => {
  mock.clearAllMocks();
  mocked(invoke).mockReset();
});

describe('ExportDialog', () => {
  it('exports the picked apps over the picked span', async () => {
    answer((cmd) => {
      switch (cmd) {
        case 'get_export_apps':
          return [
            { name: 'Blender', frames: 7200 },
            { name: 'Safari', frames: 600 },
          ];
        case 'choose_export_file':
          return '/Users/me/Movies/Blender.mov';
        default:
          return null;
      }
    });
    render(<ExportDialog firstDay="2026-01-01" onClose={() => {}} />);

    fireEvent.click(await screen.findByRole('checkbox', { name: /Blender/ }));
    expect(screen.getByText(/About 2h 00m in front, so about 8m 00s of video/)).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: '1 min' }));
    fireEvent.change(screen.getByLabelText('From'), { target: { value: '2026-03-01T09:00' } });
    fireEvent.click(screen.getByRole('button', { name: 'Export…' }));

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith('start_export', {
        request: {
          start: '2026-03-01T09:00',
          end: expect.any(String),
          apps: ['Blender'],
          step: 4,
          output: '/Users/me/Movies/Blender.mov',
          format: 'video',
        },
      }),
    );
    expect(invoke).toHaveBeenCalledWith('get_export_apps', { start: '2026-03-01T09:00', end: expect.any(String) });
  });

  it('shows an export that is already running, and can cancel it', async () => {
    answer((cmd) =>
      cmd === 'get_export_status'
        ? { state: 'encoding', done: 50, total: 200, output: '/x.mov', error: null, skipped: 0 }
        : [],
    );
    render(<ExportDialog firstDay={null} onClose={() => {}} />);

    expect(await screen.findByText('Encoding: 50 of 200 frames')).toBeInTheDocument();
    expect(screen.getByRole('progressbar')).toHaveAttribute('aria-valuenow', '25');
    fireEvent.click(screen.getByRole('button', { name: 'Cancel export' }));
    expect(invoke).toHaveBeenCalledWith('cancel_export');
  });

  it('shows once how an export that ended while it was closed went', async () => {
    const failed = { state: 'failed', done: 0, total: 0, output: '/x.mov', error: 'The encoder failed: boom', skipped: 0 };
    answer((cmd) => (cmd === 'get_export_status' ? failed : []));
    const first = render(<ExportDialog firstDay={null} onClose={() => {}} />);

    expect(await screen.findByText('The export failed: The encoder failed: boom')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: 'Back' }));
    first.unmount();

    render(<ExportDialog firstDay={null} onClose={() => {}} />);
    await waitFor(() => expect(invoke).toHaveBeenCalledTimes(4));
    expect(screen.queryByText(/The export failed/)).not.toBeInTheDocument();
  });

  it('starts nothing when the save dialog is cancelled', async () => {
    answer((cmd) => (cmd === 'get_export_apps' ? [] : null));
    render(<ExportDialog firstDay={null} onClose={() => {}} />);

    expect(await screen.findByText('No app was recorded on these days.')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: 'Export…' }));
    await waitFor(() => expect(invoke).toHaveBeenCalledWith('choose_export_file', { name: expect.stringMatching(/^Timelapse .*\.mov$/), timeline: false }));
    expect(invoke).not.toHaveBeenCalledWith('start_export', expect.anything());
  });

  it('exports a Resolve timeline at full speed, named .xml', async () => {
    answer((cmd) => {
      switch (cmd) {
        case 'get_export_apps':
          return [{ name: 'Blender', frames: 7200 }];
        case 'choose_export_file':
          return '/Users/me/Movies/Blender.xml';
        default:
          return null;
      }
    });
    render(<ExportDialog firstDay={null} onClose={() => {}} />);

    fireEvent.click(await screen.findByRole('checkbox', { name: /Blender/ }));
    fireEvent.click(screen.getByRole('button', { name: '1 min' }));
    fireEvent.click(screen.getByRole('button', { name: 'DaVinci Resolve timeline' }));
    expect(screen.queryByRole('group', { name: 'Speed' })).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: 'Export…' }));

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith('start_export', {
        request: expect.objectContaining({ apps: ['Blender'], step: 1, format: 'resolve', output: '/Users/me/Movies/Blender.xml' }),
      }),
    );
    expect(invoke).toHaveBeenCalledWith('choose_export_file', { name: expect.stringMatching(/^Blender .*\.xml$/), timeline: true });
  });
});

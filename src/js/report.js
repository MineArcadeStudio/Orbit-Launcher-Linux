// "Get logs": a zip with the launcher's logs (and an instance's game logs and crash reports),
// sign-in tokens removed, saved in Downloads and shown in the file manager so it can be dragged
// straight into a bug report on Discord.
import * as api from './api.js';
import { errorText } from './tauri.js';
import { toast } from './ui.js';

/** instanceId: also include that instance's game logs and crash reports. */
export async function getLogs(instanceId = null) {
  const id = toast('Collecting logs…', { kind: 'loading' });
  try {
    const report = await api.system.collectLogs(instanceId);
    const file = report.path.split(/[\\/]/).pop();
    toast('Logs saved', {
      id,
      kind: 'success',
      duration: 12000,
      description: `${file} is in your Downloads folder, with passwords and sign-in tokens taken out. Drag it into your report on Discord.`,
    });
    return report;
  } catch (error) {
    toast("Couldn't collect the logs", { id, kind: 'error', description: errorText(error) });
    return null;
  }
}

export type HarnessSwitch = { from: string; to: string };

type SwitchableChat = {
  harness: string; switching?: string; running: boolean;
  archived?: boolean; watch?: boolean; busy?: boolean; waiting?: boolean;
};

export function harnessName(harness: string): string {
  return harness.charAt(0).toUpperCase() + harness.slice(1);
}

export function switchTargets(routes: HarnessSwitch[], harness: string): string[] {
  return routes.filter(({ from }) => from === harness).map(({ to }) => to);
}

export function switchActions(routes: HarnessSwitch[], chat: SwitchableChat) {
  if (chat.archived || chat.watch || chat.busy || chat.waiting) return [];
  if (chat.switching) {
    return chat.running ? [] : [{ to: chat.switching, label: `Retry ${harnessName(chat.switching)}` }];
  }
  return switchTargets(routes, chat.harness).map((to) => ({
    to,
    label: `Continue in ${harnessName(to)}`,
  }));
}

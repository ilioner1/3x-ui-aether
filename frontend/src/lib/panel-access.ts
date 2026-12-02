const role = typeof document === 'undefined' ? null : document.querySelector('meta[name="x-ui-role"]')?.getAttribute('content');
export const isLimitedOwner = role === 'owner';
export const isDelegatedPanel = isLimitedOwner || role === 'delegate';
export const panelRoutePrefix = isLimitedOwner ? '/owner' : isDelegatedPanel ? '/admin/panel' : '/panel';

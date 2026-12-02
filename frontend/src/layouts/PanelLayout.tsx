import { isDelegatedPanel } from '@/lib/panel-access';
import { lazy, Suspense } from 'react';
import { Outlet } from 'react-router';

import { useWebSocketBridge } from '@/api/websocketBridge';
import { usePageTitle } from '@/hooks/usePageTitle';
import CommandPalette from '@/components/command-palette/CommandPalette';

const VanillaWorkspace = lazy(() => import('./vanilla/VanillaWorkspace'));

function MasterTools() {
  useWebSocketBridge();
  return <CommandPalette />;
}

export default function PanelLayout() {
  usePageTitle();
  if (isDelegatedPanel) return <Suspense fallback={null}><VanillaWorkspace><Outlet /></VanillaWorkspace></Suspense>;
  return (
    <>
      <Outlet />
      {!isDelegatedPanel && <MasterTools />}
    </>
  );
}

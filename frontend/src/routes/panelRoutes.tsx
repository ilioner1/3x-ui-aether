import { isDelegatedPanel, isLimitedOwner } from '@/lib/panel-access';
import { lazy } from 'react';
import type { ComponentType } from 'react';
import {
  ApiOutlined,
  ClusterOutlined,
  CrownOutlined,
  DashboardOutlined,
  ExportOutlined,
  GlobalOutlined,
  ImportOutlined,
  SettingOutlined,
  SafetyOutlined,
  BarChartOutlined,
  SwapOutlined,
  TagsOutlined,
  TeamOutlined,
  ToolOutlined,
} from '@ant-design/icons';

const IndexPage = lazy(() => import('@/pages/index/IndexPage'));
const OwnerClients = lazy(() => import('@/pages/owner/OwnerWorkspace').then(m => ({ default: m.OwnerClients })));
const OwnerInbounds = lazy(() => import('@/pages/owner/OwnerWorkspace').then(m => ({ default: m.OwnerInbounds })));
const InboundsPage = lazy(() => import('@/pages/inbounds/InboundsPage'));
const ClientsPage = lazy(() => import('@/pages/clients/ClientsPage'));
const AdminsPage = lazy(() => import('@/pages/admins/AdminsPage'));
const GroupsPage = lazy(() => import('@/pages/groups/GroupsPage'));
const NodesPage = lazy(() => import('@/pages/nodes/NodesPage'));
const HostsPage = lazy(() => import('@/pages/hosts/HostsPage'));
const SettingsPage = lazy(() => import('@/pages/settings/SettingsPage'));
const XrayPage = lazy(() => import('@/pages/xray/XrayPage'));
const ApiDocsPage = lazy(() => import('@/pages/api-docs/ApiDocsPage'));
const SponsorsPage = lazy(() => import('@/pages/sponsors/SponsorsPage'));

export interface PanelRoute {
  path: string;
  titleKey: string;
  icon: ComponentType;
  component: ComponentType;
}

// The router, the sidebar, the page titles and the command palette all read this list, so a
// page cannot go missing from one of them.
const ALL_PANEL_ROUTES: PanelRoute[] = [
  { path: '/', titleKey: 'menu.dashboard', icon: DashboardOutlined, component: IndexPage },
  { path: '/inbounds', titleKey: 'menu.inbounds', icon: ImportOutlined, component: isLimitedOwner ? OwnerInbounds : InboundsPage },
  { path: '/clients', titleKey: 'menu.clients', icon: TeamOutlined, component: isLimitedOwner ? OwnerClients : ClientsPage },
  { path: '/admins', titleKey: 'menu.admins', icon: SafetyOutlined, component: AdminsPage },
  {
    path: '/admins-clients',
    titleKey: 'menu.adminsClients',
    icon: TeamOutlined,
    component: ClientsPage,
  },
  {
    path: '/admins-reports',
    titleKey: 'menu.adminReports',
    icon: BarChartOutlined,
    component: AdminsPage,
  },
  { path: '/groups', titleKey: 'menu.groups', icon: TagsOutlined, component: GroupsPage },
  { path: '/nodes', titleKey: 'menu.nodes', icon: ClusterOutlined, component: NodesPage },
  { path: '/hosts', titleKey: 'menu.hosts', icon: GlobalOutlined, component: HostsPage },
  { path: '/outbound', titleKey: 'menu.outbounds', icon: ExportOutlined, component: XrayPage },
  { path: '/routing', titleKey: 'menu.routing', icon: SwapOutlined, component: XrayPage },
  { path: '/settings', titleKey: 'menu.settings', icon: SettingOutlined, component: SettingsPage },
  { path: '/xray', titleKey: 'menu.xray', icon: ToolOutlined, component: XrayPage },
  { path: '/api-docs', titleKey: 'menu.apiDocs', icon: ApiOutlined, component: ApiDocsPage },
  { path: '/sponsors', titleKey: 'menu.sponsors', icon: CrownOutlined, component: SponsorsPage },
];

export const PANEL_ROUTES = isLimitedOwner
  ? ALL_PANEL_ROUTES.filter(({ path }) => ['/', '/inbounds', '/clients', '/admins', '/admins-reports'].includes(path))
  : isDelegatedPanel
  ? ALL_PANEL_ROUTES.filter(
      ({ path }) => path === '/' || path === '/inbounds' || path === '/clients',
    )
  : ALL_PANEL_ROUTES;

export const PANEL_ROUTE_PATHS = PANEL_ROUTES.map((route) => route.path);

export const PANEL_TITLE_KEYS: Record<string, string> = Object.fromEntries(
  PANEL_ROUTES.map((route) => [route.path, route.titleKey]),
);

import { useId, useRef, useState, type ReactNode } from 'react';
import { Link, NavLink, useLocation } from 'react-router';
import { useTranslation } from 'react-i18next';
import { ConfigProvider } from 'antd';
import {
  CloseOutlined,
  LogoutOutlined,
  MenuOutlined,
  MoonOutlined,
  SunOutlined,
  UserOutlined,
} from '@ant-design/icons';

import { httpRequest } from '@/api/http-init';
import { useTheme } from '@/hooks/useTheme';
import { isLimitedOwner } from '@/lib/panel-access';
import { PANEL_ROUTES, PANEL_TITLE_KEYS } from '@/routes/panelRoutes';
import { HttpUtil } from '@/utils';
import mark from './mark.svg';
import './base.css';
import './admin.css';
import './panel.css';

export default function VanillaWorkspace({ children }: { children: ReactNode }) {
  const { t, i18n } = useTranslation();
  const { pathname } = useLocation();
  const { isDark, toggleTheme } = useTheme();
  const dialog = useRef<HTMLDialogElement>(null);
  const drawerId = useId();
  const [drawerOpen, setDrawerOpen] = useState(false);
  const [signingOut, setSigningOut] = useState(false);
  const [error, setError] = useState('');
  const direction = i18n.dir();
  const navigationLabel = t('commandPalette.navigation');

  async function logout() {
    setSigningOut(true);
    setError('');
    try {
      if (isLimitedOwner) {
        const result = await HttpUtil.post('/owner/logout', undefined, { silent: true });
        if (!result.success) throw new Error();
      } else {
        await httpRequest('POST', '/admin/logout');
      }
      window.location.assign(
        (window.X_UI_BASE_PATH || '/') + (isLimitedOwner ? 'owner/' : 'admin/'),
      );
    } catch {
      setError(t('somethingWentWrong'));
      setSigningOut(false);
      dialog.current?.close();
    }
  }

  const brand = (
    <Link to="/" className="brand-link brand" onClick={() => dialog.current?.close()}>
      <img className="brand-mark" alt="" src={mark} />
      <span>3X-UI</span>
    </Link>
  );
  const navigation = (className: string) => (
    <nav className={className} aria-label={navigationLabel}>
      {PANEL_ROUTES.map(({ path, titleKey, icon: Icon }) => (
        <NavLink
          key={path}
          to={path}
          end
          onClick={() => dialog.current?.close()}
          className={({ isActive }) => 'sidebar-link' + (isActive ? ' active' : '')}
        >
          <Icon />
          <span className="sidebar-text">{t(titleKey)}</span>
        </NavLink>
      ))}
    </nav>
  );
  const account = (
    <div className="sidebar-bottom">
      <div className="sidebar-account">
        <span className="avatar" aria-hidden="true">
          <UserOutlined aria-hidden />
        </span>
        <span className="account-info">
          <strong>{t(isLimitedOwner ? 'delegated.limitedOwner' : 'delegated.admin')}</strong>
        </span>
        <button
          type="button"
          className="icon-button"
          aria-label={t('logout')}
          title={t('logout')}
          disabled={signingOut}
          onClick={logout}
        >
          <LogoutOutlined aria-hidden />
        </button>
      </div>
    </div>
  );

  return (
    <ConfigProvider direction={direction}>
      <div
        className="app-shell vanilla-panel"
        data-theme={isDark ? 'dark' : 'light'}
        dir={direction}
      >
        <a className="skip-link" href="#delegated-content">
          {t('delegated.skip')}
        </a>
        <aside className="sidebar">
          <div className="sidebar-header">{brand}</div>
          {navigation('sidebar-nav')}
          {account}
        </aside>
        <div className="workspace">
          <header className="topbar">
            <div className="topbar-inner">
              <button
                type="button"
                className="icon-button mobile-menu"
                aria-label={navigationLabel}
                aria-haspopup="dialog"
                aria-controls={drawerId}
                aria-expanded={drawerOpen}
                onClick={() => {
                  dialog.current?.showModal();
                  setDrawerOpen(true);
                }}
              >
                <MenuOutlined aria-hidden />
              </button>
              <div className="header-title">
                <h1>{t(PANEL_TITLE_KEYS[pathname] || 'menu.dashboard')}</h1>
              </div>
              <div className="header-tools">
                <button
                  type="button"
                  className="icon-button"
                  aria-label={t('menu.theme')}
                  aria-pressed={isDark}
                  onClick={toggleTheme}
                >
                  {isDark ? <SunOutlined aria-hidden /> : <MoonOutlined aria-hidden />}
                </button>
              </div>
            </div>
          </header>
          <main className="content" id="delegated-content" tabIndex={-1}>
            {error && (
              <p className="workspace-alert" role="alert">
                {error}
              </p>
            )}
            {children}
          </main>
        </div>
        {navigation('mobile-navigation')}
        <dialog
          id={drawerId}
          ref={dialog}
          className="navigation-drawer"
          aria-label={navigationLabel}
          onClose={() => setDrawerOpen(false)}
        >
          <div className="drawer-layout">
            <header className="drawer-heading">
              {brand}
              <button
                type="button"
                className="icon-button"
                aria-label={t('close')}
                onClick={() => dialog.current?.close()}
              >
                <CloseOutlined aria-hidden />
              </button>
            </header>
            {navigation('sidebar-nav')}
            {account}
          </div>
        </dialog>
      </div>
    </ConfigProvider>
  );
}

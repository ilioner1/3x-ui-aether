import { useRef, useState, type ReactNode } from 'react';
import { Link, NavLink, useLocation } from 'react-router';
import { useTranslation } from 'react-i18next';
import { CloseOutlined, LogoutOutlined, MenuOutlined, MoonOutlined, SunOutlined, UserOutlined } from '@ant-design/icons';
import { PANEL_ROUTES, PANEL_TITLE_KEYS } from '@/routes/panelRoutes';
import { isLimitedOwner } from '@/lib/panel-access';
import { HttpUtil } from '@/utils';
import mark from './mark.svg';
import './base.css';
import './admin.css';
import './panel.css';

export default function VanillaWorkspace({children}: {children: ReactNode}) {
  const {t} = useTranslation();
  const {pathname} = useLocation();
  const dialog = useRef<HTMLDialogElement>(null);
  const [dark,setDark] = useState(() => {
    const saved = localStorage.getItem('vanilla-panel-theme');
    return saved ? saved === 'dark' : matchMedia('(prefers-color-scheme: dark)').matches;
  });
  const [error,setError] = useState('');
  function toggle() {
    localStorage.setItem('vanilla-panel-theme', dark ? 'light' : 'dark');
    setDark(!dark);
  }
  async function logout() {
    try {
      const result = await HttpUtil.post(isLimitedOwner ? '/owner/logout' : '/admin/logout');
      if (isLimitedOwner && !result?.success) throw new Error();
      window.location.assign((window.X_UI_BASE_PATH || '/') + (isLimitedOwner ? 'owner/' : 'admin/'));
    } catch { setError(t('somethingWentWrong')); }
  }
  const brand = <Link to="/" className="brand-link brand"><img className="brand-mark" alt="" src={mark}/><span>3X-UI</span></Link>;
  const nav = <nav className="sidebar-nav">{PANEL_ROUTES.map(({path,titleKey,icon:Icon}) =>
    <NavLink key={path} to={path} end onClick={()=>dialog.current?.close()} className={({isActive})=>'sidebar-link'+(isActive?' active':'')}><Icon/><span className="sidebar-text">{t(titleKey)}</span></NavLink>)}</nav>;
  const account = <div className="sidebar-bottom"><div className="sidebar-account"><span className="avatar"><UserOutlined/></span><strong>{isLimitedOwner?'Owner':t('menu.admins')}</strong><button className="icon-button" aria-label={t('logout')} title={t('logout')} onClick={logout}><LogoutOutlined/></button></div></div>;
  return <div className="app-shell vanilla-panel" data-theme={dark?'dark':'light'}>
    <aside className="sidebar"><div className="sidebar-header">{brand}</div>{nav}{account}</aside>
    <div className="workspace"><header className="topbar"><div className="topbar-inner">
      <div className="header-title"><h1>{t(PANEL_TITLE_KEYS[pathname] || 'menu.dashboard')}</h1></div>
      <div className="header-tools"><button className="icon-button" aria-label={t('menu.theme')} onClick={toggle}>{dark?<SunOutlined/>:<MoonOutlined/>}</button></div>
      <button className="icon-button mobile-menu" aria-label={t('menu.dashboard')} aria-haspopup="dialog" onClick={()=>dialog.current?.showModal()}><MenuOutlined/></button>
    </div></header><div className="content">{error && <p role="alert">{error}</p>}{children}</div></div>
    <dialog ref={dialog} className="navigation-drawer" onClick={e=>{if(e.target===dialog.current)dialog.current?.close()}}>
      <div className="drawer-layout"><header className="drawer-heading">{brand}<button className="icon-button" aria-label={t('close')} onClick={()=>dialog.current?.close()}><CloseOutlined/></button></header>{nav}{account}</div>
    </dialog>
  </div>;
}

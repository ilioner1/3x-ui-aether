import { MoonOutlined, SearchOutlined, SunOutlined } from '@ant-design/icons';
import { Button } from 'antd';
import { useLocation } from 'react-router';
import { useTranslation } from 'react-i18next';
import {
  paletteShortcutModifier,
  useCommandPalette,
} from '@/components/command-palette/useCommandPalette';
import { useTheme } from '@/hooks/useTheme';
import { isDelegatedPanel } from '@/lib/panel-access';
import { PANEL_TITLE_KEYS } from '@/routes/panelRoutes';

export default function PanelTopbar() {
  return isDelegatedPanel ? null : <MasterPanelTopbar />;
}

function MasterPanelTopbar() {
  const { pathname } = useLocation();
  const { t } = useTranslation();
  const { isDark, toggleTheme } = useTheme();
  const { open: openPalette } = useCommandPalette();
  const title = PANEL_TITLE_KEYS[pathname];

  return (
    <header className="panel-topbar">
      <div className="panel-topbar-inner">
        <h1>{title ? t(title) : '3X-UI'}</h1>
        <div className="panel-topbar-tools">
          {!isDelegatedPanel && (
            <Button
              className="panel-topbar-search"
              icon={<SearchOutlined aria-hidden />}
              onClick={openPalette}
              aria-label={t('commandPalette.title')}
            >
              <span>{t('commandPalette.search')}</span>
              <kbd>{paletteShortcutModifier} K</kbd>
            </Button>
          )}
          <Button
            type="text"
            icon={isDark ? <SunOutlined aria-hidden /> : <MoonOutlined aria-hidden />}
            onClick={toggleTheme}
            aria-label={t('menu.theme')}
          />
        </div>
      </div>
    </header>
  );
}

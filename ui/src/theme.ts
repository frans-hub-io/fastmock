import { Badge, Button, Card, createTheme, Drawer, Modal, Paper, rem, SegmentedControl, Tooltip, type CSSVariablesResolver, type MantineColorsTuple } from '@mantine/core';
import { BRAND_GRAPHITE, BRAND_PURPLE, BRAND_YELLOW } from './brand/brand.gen';

const fhPurple: MantineColorsTuple = BRAND_PURPLE;
const fhYellow: MantineColorsTuple = BRAND_YELLOW;
const gray: MantineColorsTuple = BRAND_GRAPHITE;
// Mantine's dark scale runs from text (0) to the darkest surface (9); steps 4 and 6-9 are the brand's dark border,
// raised surface, surface, canvas and code background.
const dark: MantineColorsTuple = ['#F8F3FF', '#DDD2EA', '#BBABCD', '#8B78A4', '#5E4D72', '#38264A', '#2D1C40', '#21132F', '#140A1F', '#0E0617'];
// Mantine red with the brand's danger colours as the filled shades, so danger buttons keep white text.
const red: MantineColorsTuple = ['#FFF5F5', '#FFE3E3', '#FFC9C9', '#FFA8A8', '#FF8787', '#FF6B6B', '#FA5252', '#C2183F', '#A30F35', '#7D0A28'];

const SANS = "'Geologica', system-ui, -apple-system, 'Segoe UI', Roboto, sans-serif";
const MONO = "'JetBrains Mono', ui-monospace, SFMono-Regular, Menlo, Consolas, monospace";

/**
 * The FransHub Mantine theme: brand palettes, Geologica and JetBrains Mono, square panels, the brand spacing scale and
 * violet primary buttons. A copy of the theme of `@franshub/ui-shell`; its CSS variables are in `styles/mantine-theme.css`.
 */
export const theme = createTheme({
  primaryColor: 'fhPurple',
  primaryShade: { light: 7, dark: 7 },
  colors: { fhPurple, fhYellow, gray, dark, red },
  autoContrast: true,
  // Black or white text, whichever contrasts more with a filled color: both stay at 4.5:1 or above.
  luminanceThreshold: 0.179,
  defaultRadius: 'md',
  // Controls have a 4px corner (xs to md); panels, cards and dialogs are square (lg, xl).
  radius: { xs: rem(4), sm: rem(4), md: rem(4), lg: rem(0), xl: rem(0) },
  spacing: { xs: rem(8), sm: rem(12), md: rem(16), lg: rem(24), xl: rem(32) },
  // The brand has no shadows: global.css sets --fm-shadow-* to none and gives floating panels a border.
  shadows: { xs: 'var(--fm-shadow-xs)', sm: 'var(--fm-shadow-sm)', md: 'var(--fm-shadow-md)', lg: 'var(--fm-shadow-lg)', xl: 'var(--fm-shadow-xl)' },
  cursorType: 'pointer',
  fontFamily: SANS,
  fontFamilyMonospace: MONO,
  headings: { fontFamily: SANS, fontWeight: '700' },
  components: {
    Tooltip: Tooltip.extend({ defaultProps: { withArrow: true } }),
    Modal: Modal.extend({ defaultProps: { radius: 'lg', overlayProps: { backgroundOpacity: 0.6, blur: 0 } } }),
    Drawer: Drawer.extend({ defaultProps: { overlayProps: { backgroundOpacity: 0.6, blur: 0 } } }),
    Paper: Paper.extend({ defaultProps: { radius: 'lg' } }),
    Card: Card.extend({ defaultProps: { radius: 'lg' } }),
    Badge: Badge.extend({ defaultProps: { radius: 'sm' } }),
    SegmentedControl: SegmentedControl.extend({ defaultProps: { radius: 'md' } }),
    // Primary actions use the brand violet in every product; other variants and explicit colors keep Mantine's rules.
    Button: Button.extend({
      vars: (t, props) => {
        const filled = (props.variant ?? 'filled') === 'filled';
        if (!filled || (props.color && props.color !== t.primaryColor)) return { root: {} };
        return {
          root: {
            '--button-bg': 'var(--fh-color-accent)',
            '--button-hover': 'var(--fh-color-button-hover)',
            '--button-color': 'var(--fh-color-on-accent)',
            '--button-hover-color': 'var(--fh-color-on-accent)',
            '--button-bd': `${rem(1)} solid transparent`,
          },
        };
      },
    }),
  },
});

const SEMANTIC: Record<string, string> = { red: 'danger', orange: 'warning', yellow: 'warning', green: 'success', blue: 'info', cyan: 'info' };

/**
 * Scheme variables on top of Mantine's defaults. The values point at the brand tokens (`--fh-*`), which follow
 * the color scheme, so the same values serve both schemes.
 */
export const cssVariablesResolver: CSSVariablesResolver = () => {
  const shared: Record<string, string> = {
    '--mantine-color-body': 'var(--fh-color-surface)',
    '--mantine-color-text': 'var(--fh-color-text)',
    '--mantine-color-bright': 'var(--fh-color-text)',
    '--mantine-color-anchor': 'var(--fh-color-link)',
    '--mantine-color-dimmed': 'var(--fh-color-text-muted)',
    '--mantine-color-default': 'var(--fh-color-surface-raised)',
    '--mantine-color-default-color': 'var(--fh-color-text)',
    '--mantine-color-default-border': 'var(--fh-color-border)',
    '--mantine-color-error': 'var(--fh-semantic-danger-fg)',
    '--mantine-color-success': 'var(--fh-semantic-success-fg)',
    '--mantine-color-disabled': 'var(--fh-color-button-disabled)',
    '--mantine-color-disabled-color': 'var(--fh-color-button-disabled-fg)',
    '--mantine-color-disabled-border': 'var(--fh-color-border)',
  };
  for (const [color, tone] of Object.entries(SEMANTIC)) {
    shared[`--mantine-color-${color}-light`] = `var(--fh-semantic-${tone}-bg)`;
    shared[`--mantine-color-${color}-light-color`] = `var(--fh-semantic-${tone}-fg)`;
  }
  return {
    variables: {},
    light: {
      ...shared,
      '--mantine-color-default-hover': 'var(--mantine-color-gray-1)',
      '--mantine-color-placeholder': 'var(--mantine-color-gray-5)',
    },
    dark: {
      ...shared,
      '--mantine-color-default-hover': 'var(--mantine-color-dark-5)',
      '--mantine-color-placeholder': 'var(--mantine-color-dark-2)',
      // Purple 5 keeps white text above 4.5:1 and the fill above 3:1 against the dark surfaces.
      '--mantine-color-fhPurple-filled': 'var(--mantine-color-fhPurple-5)',
      '--mantine-color-fhPurple-filled-hover': 'var(--mantine-color-fhPurple-6)',
      '--mantine-color-fhPurple-light': 'var(--fh-color-selection)',
      '--mantine-color-fhPurple-light-hover': 'var(--mantine-color-fhPurple-8)',
    },
  };
};

import { BRAND_MARKS, type BrandName } from './brand.gen';
import { isBrandName } from './names';
import classes from './ProductMark.module.css';

export interface ProductMarkProps {
  name: BrandName;
  /** Width and height in pixels; at least 16. */
  size?: number;
}

/** The mark of FransHub or one of its products. Decorative: put the name next to it. */
export function ProductMark({ name, size = 26 }: ProductMarkProps) {
  const { ink, socket } = BRAND_MARKS[name];
  return (
    <svg className={classes.mark} data-brand={name} viewBox="0 0 100 100" width={size} height={size} aria-hidden focusable="false">
      <g className={classes.ink}>
        {ink.map(([x, y, w, h]) => (
          <rect key={`${String(x)}-${String(y)}-${String(w)}`} x={x} y={y} width={w} height={h} />
        ))}
      </g>
      <rect className={classes.socket} x={socket[0]} y={socket[1]} width={20} height={20} />
    </svg>
  );
}

/** The product name as the brand writes it: a light "Fast" and a heavy second part. */
export function ProductName({ name }: { name: string }) {
  if (!isBrandName(name) || name === 'FransHub') return name;
  return (
    <>
      <span className={classes.light}>Fast</span>
      {name.slice(4)}
    </>
  );
}

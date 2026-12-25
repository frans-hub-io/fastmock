import { BRAND_MARKS, type BrandName } from './brand.gen';

export function isBrandName(name: string): name is BrandName {
  return Object.hasOwn(BRAND_MARKS, name);
}

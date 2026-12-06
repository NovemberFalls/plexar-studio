// Minimal typing for the one `qrcode` call Studio makes (RemoteSettings pairing QR).
// The package ships no types and @types/qrcode is not a dependency.
declare module "qrcode" {
  export interface QRCodeRenderOptions {
    margin?: number;
    width?: number;
  }
  export function toDataURL(text: string, options?: QRCodeRenderOptions): Promise<string>;
  const QRCode: { toDataURL: typeof toDataURL };
  export default QRCode;
}

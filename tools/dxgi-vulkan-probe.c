#define COBJMACROS
#define INITGUID
#include <windows.h>
#include <dxgi1_6.h>
#include <d3d12.h>
#include <stdio.h>
typedef HRESULT (WINAPI *CreateDevice)(IUnknown*,D3D_FEATURE_LEVEL,REFIID,void**);
int main(void){
 IDXGIFactory6 *factory=NULL;HRESULT hr=CreateDXGIFactory1(&IID_IDXGIFactory6,(void**)&factory);
 printf("CreateDXGIFactory6 hr=0x%08lx\n",(unsigned long)hr);if(FAILED(hr))return 1;
 char path[4096];GetModuleFileNameA(GetModuleHandleA("dxgi.dll"),path,sizeof(path));printf("DXGI module=%s\n",path);
 IDXGIAdapter1 *adapter=NULL;hr=IDXGIFactory6_EnumAdapters1(factory,0,&adapter);if(FAILED(hr))return 2;
 DXGI_ADAPTER_DESC1 desc;IDXGIAdapter1_GetDesc1(adapter,&desc);
 printf("Adapter=%ls vendor=0x%04x device=0x%04x flags=0x%x\n",desc.Description,desc.VendorId,desc.DeviceId,desc.Flags);
 printf("DedicatedVideoMemory=%llu DedicatedSystemMemory=%llu SharedSystemMemory=%llu bytes\n",(unsigned long long)desc.DedicatedVideoMemory,(unsigned long long)desc.DedicatedSystemMemory,(unsigned long long)desc.SharedSystemMemory);
 IDXGIAdapter3 *a3=NULL;if(SUCCEEDED(IDXGIAdapter1_QueryInterface(adapter,&IID_IDXGIAdapter3,(void**)&a3))){
  for(int i=0;i<2;i++){DXGI_QUERY_VIDEO_MEMORY_INFO m={0};hr=IDXGIAdapter3_QueryVideoMemoryInfo(a3,0,i,&m);printf("Memory %s hr=0x%08lx budget=%llu usage=%llu availableReservation=%llu reservation=%llu\n",i?"NON_LOCAL":"LOCAL",(unsigned long)hr,(unsigned long long)m.Budget,(unsigned long long)m.CurrentUsage,(unsigned long long)m.AvailableForReservation,(unsigned long long)m.CurrentReservation);}IDXGIAdapter3_Release(a3);
 }
 for(UINT i=0;;i++){IDXGIOutput *o=NULL;if(FAILED(IDXGIAdapter1_EnumOutputs(adapter,i,&o)))break;DXGI_OUTPUT_DESC d;IDXGIOutput_GetDesc(o,&d);printf("Output %u=%ls desktop=%ld,%ld-%ld,%ld attached=%d rotation=%u\n",i,d.DeviceName,d.DesktopCoordinates.left,d.DesktopCoordinates.top,d.DesktopCoordinates.right,d.DesktopCoordinates.bottom,d.AttachedToDesktop,d.Rotation);IDXGIOutput_Release(o);}
 HMODULE m=LoadLibraryA("d3d12.dll");CreateDevice create=(CreateDevice)GetProcAddress(m,"D3D12CreateDevice");ID3D12Device *device=NULL;hr=create((IUnknown*)adapter,D3D_FEATURE_LEVEL_12_0,&IID_ID3D12Device,(void**)&device);printf("D3D12 device hr=0x%08lx\n",(unsigned long)hr);if(FAILED(hr))return 3;
 GetModuleFileNameA(m,path,sizeof(path));printf("D3D12 module=%s\n",path);
 D3D12_FEATURE_DATA_ARCHITECTURE1 arch={0};hr=ID3D12Device_CheckFeatureSupport(device,D3D12_FEATURE_ARCHITECTURE1,&arch,sizeof(arch));printf("Architecture hr=0x%08lx UMA=%d CacheCoherentUMA=%d IsolatedMMU=%d\n",(unsigned long)hr,arch.UMA,arch.CacheCoherentUMA,arch.IsolatedMMU);
 D3D12_FEATURE_DATA_D3D12_OPTIONS4 opt4={0};hr=ID3D12Device_CheckFeatureSupport(device,D3D12_FEATURE_D3D12_OPTIONS4,&opt4,sizeof(opt4));printf("Native16BitShaderOpsSupported=%d hr=0x%08lx\n",opt4.Native16BitShaderOpsSupported,(unsigned long)hr);
 D3D12_FEATURE_DATA_D3D12_OPTIONS1 opt={0};hr=ID3D12Device_CheckFeatureSupport(device,D3D12_FEATURE_D3D12_OPTIONS1,&opt,sizeof(opt));printf("Wave hr=0x%08lx min=%u max=%u lanes=%d\n",(unsigned long)hr,opt.WaveLaneCountMin,opt.WaveLaneCountMax,opt.WaveOps);
 D3D12_COMMAND_QUEUE_DESC qd={0};ID3D12CommandQueue *q=NULL;hr=ID3D12Device_CreateCommandQueue(device,&qd,&IID_ID3D12CommandQueue,(void**)&q);printf("Queue hr=0x%08lx\n",(unsigned long)hr);
 HWND window=CreateWindowExA(0,"STATIC","DXGI probe (hidden)",WS_OVERLAPPEDWINDOW,0,0,320,180,NULL,NULL,GetModuleHandleA(NULL),NULL);
 DXGI_SWAP_CHAIN_DESC1 sd={0};sd.Width=320;sd.Height=180;sd.Format=DXGI_FORMAT_R8G8B8A8_UNORM;sd.SampleDesc.Count=1;sd.BufferUsage=DXGI_USAGE_RENDER_TARGET_OUTPUT;sd.BufferCount=2;sd.SwapEffect=DXGI_SWAP_EFFECT_FLIP_DISCARD;sd.AlphaMode=DXGI_ALPHA_MODE_IGNORE;IDXGISwapChain1 *sc=NULL;
 if(q&&window){hr=IDXGIFactory6_CreateSwapChainForHwnd(factory,(IUnknown*)q,window,&sd,NULL,NULL,&sc);printf("Hidden swapchain hr=0x%08lx size=320x180 format=%u buffers=2 flip_discard; no Present or rendering\n",(unsigned long)hr,(unsigned)sd.Format);if(sc)IDXGISwapChain1_Release(sc);}
 if(window)DestroyWindow(window);if(q)ID3D12CommandQueue_Release(q);ID3D12Device_Release(device);IDXGIAdapter1_Release(adapter);IDXGIFactory6_Release(factory);return 0;
}

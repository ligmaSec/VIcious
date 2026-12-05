#define main dxgi_probe_main
#include "dxgi-vulkan-probe.c"
#undef main
static int roundtrip(void){
 ID3D12Device *d=NULL;ID3D12CommandQueue *q=NULL;ID3D12CommandAllocator *a=NULL;ID3D12GraphicsCommandList *l=NULL;ID3D12Resource *r[3]={0};ID3D12Fence *f=NULL;
 HRESULT hr=D3D12CreateDevice(NULL,D3D_FEATURE_LEVEL_12_0,&IID_ID3D12Device,(void**)&d);if(FAILED(hr))return 10;
 D3D12_COMMAND_QUEUE_DESC qd={0};hr=ID3D12Device_CreateCommandQueue(d,&qd,&IID_ID3D12CommandQueue,(void**)&q);if(FAILED(hr))return 11;
 hr=ID3D12Device_CreateCommandAllocator(d,D3D12_COMMAND_LIST_TYPE_DIRECT,&IID_ID3D12CommandAllocator,(void**)&a);if(FAILED(hr))return 12;
 hr=ID3D12Device_CreateCommandList(d,0,D3D12_COMMAND_LIST_TYPE_DIRECT,a,NULL,&IID_ID3D12GraphicsCommandList,(void**)&l);if(FAILED(hr))return 13;
 D3D12_RESOURCE_DESC rd={0};rd.Dimension=D3D12_RESOURCE_DIMENSION_BUFFER;rd.Width=65536;rd.Height=1;rd.DepthOrArraySize=1;rd.MipLevels=1;rd.SampleDesc.Count=1;rd.Layout=D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
 D3D12_HEAP_TYPE types[]={D3D12_HEAP_TYPE_UPLOAD,D3D12_HEAP_TYPE_DEFAULT,D3D12_HEAP_TYPE_READBACK};
 for(int i=0;i<3;i++){D3D12_HEAP_PROPERTIES hp={0};hp.Type=types[i];hr=ID3D12Device_CreateCommittedResource(d,&hp,D3D12_HEAP_FLAG_NONE,&rd,i==0?D3D12_RESOURCE_STATE_GENERIC_READ:D3D12_RESOURCE_STATE_COPY_DEST,NULL,&IID_ID3D12Resource,(void**)&r[i]);printf("Heap type=%u creation=0x%08lx\n",types[i],(unsigned long)hr);if(FAILED(hr))return 14+i;}
 unsigned char *mapped=NULL;D3D12_RANGE empty={0,0};hr=ID3D12Resource_Map(r[0],0,&empty,(void**)&mapped);if(FAILED(hr))return 17;for(unsigned i=0;i<65536;i++)mapped[i]=(unsigned char)(i^0x5a);ID3D12Resource_Unmap(r[0],0,NULL);
 ID3D12GraphicsCommandList_CopyBufferRegion(l,r[1],0,r[0],0,65536);
 D3D12_RESOURCE_BARRIER b={0};b.Type=D3D12_RESOURCE_BARRIER_TYPE_TRANSITION;b.Transition.pResource=r[1];b.Transition.Subresource=D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES;b.Transition.StateBefore=D3D12_RESOURCE_STATE_COPY_DEST;b.Transition.StateAfter=D3D12_RESOURCE_STATE_COPY_SOURCE;ID3D12GraphicsCommandList_ResourceBarrier(l,1,&b);
 ID3D12GraphicsCommandList_CopyBufferRegion(l,r[2],0,r[1],0,65536);hr=ID3D12GraphicsCommandList_Close(l);if(FAILED(hr))return 18;
 ID3D12CommandList *lists[]={(ID3D12CommandList*)l};ID3D12CommandQueue_ExecuteCommandLists(q,1,lists);
 hr=ID3D12Device_CreateFence(d,0,D3D12_FENCE_FLAG_NONE,&IID_ID3D12Fence,(void**)&f);if(FAILED(hr))return 19;HANDLE e=CreateEventA(NULL,FALSE,FALSE,NULL);hr=ID3D12CommandQueue_Signal(q,f,1);if(FAILED(hr))return 20;hr=ID3D12Fence_SetEventOnCompletion(f,1,e);if(FAILED(hr)||WaitForSingleObject(e,10000)!=WAIT_OBJECT_0)return 21;
 D3D12_RANGE range={0,65536};hr=ID3D12Resource_Map(r[2],0,&range,(void**)&mapped);if(FAILED(hr))return 22;int bad=0;for(unsigned i=0;i<65536;i++)if(mapped[i]!=(unsigned char)(i^0x5a)){bad=1;break;}ID3D12Resource_Unmap(r[2],0,&empty);
 printf("GPU upload -> default -> readback: %s (65536 bytes)\n",bad?"FAIL":"PASS");CloseHandle(e);ID3D12Fence_Release(f);for(int i=0;i<3;i++)ID3D12Resource_Release(r[i]);ID3D12GraphicsCommandList_Release(l);ID3D12CommandAllocator_Release(a);ID3D12CommandQueue_Release(q);ID3D12Device_Release(d);return bad?23:0;
}
int main(void){int rc=dxgi_probe_main();return rc?rc:roundtrip();}

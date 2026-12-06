/* vkd3d-proton ID3D12DXVKInteropDevice::GetVulkanQueueInfo. */
static void queue_family(ID3D12Device *device, ID3D12CommandQueue *queue) {
 const GUID iid={0x39da4e09,0xbd1c,0x4198,{0x9f,0xae,0x86,0xbb,0xe3,0xbe,0x41,0xfd}};
 IUnknown *ext=NULL; HRESULT hr=ID3D12Device_QueryInterface(device,&iid,(void**)&ext);
 if(FAILED(hr)||!ext){printf("VK_QUEUE_INFO unavailable hr=0x%08lx\n",(unsigned long)hr);return;}
 void *vkqueue=NULL; UINT32 family=~0u;
 typedef HRESULT (STDMETHODCALLTYPE *GetInfo)(IUnknown*, ID3D12CommandQueue*, void**, UINT32*);
 GetInfo fn=(GetInfo)((void**)ext->lpVtbl)[8]; hr=fn(ext,queue,&vkqueue,&family);
 printf("VK_QUEUE_INFO hr=0x%08lx family=%u queue=%p\n",(unsigned long)hr,family,vkqueue);
 IUnknown_Release(ext);
}

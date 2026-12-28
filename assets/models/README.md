# Networks

Two small networks look at the camera's picture, on your computer only. They are built into the
program and run by `src/net.rs`; no other runtime is needed.

| File | Finds | Source | License |
| --- | --- | --- | --- |
| `selfie_segmentation.onnx` | the outline of the person, to blur the room behind them | MediaPipe Selfie Segmentation by Google, as ONNX from [onnx-community/mediapipe_selfie_segmentation](https://huggingface.co/onnx-community/mediapipe_selfie_segmentation) (`onnx/model.onnx`, revision `be49485c`) | [Apache-2.0](LICENSE-selfie_segmentation) |
| `face_detection_yunet_2023mar.onnx` | faces, to keep yours in the right place | YuNet by Shiqi Yu, from [opencv/face_detection_yunet](https://huggingface.co/opencv/face_detection_yunet) (revision `3cc26e7f`) | [MIT](LICENSE-face_detection_yunet) |

Both files are unchanged. SHA-256:

```
3241ac4ad8aa35bdaf33946776db29f7c283a413aa0b0dacb9483594b4531aad  selfie_segmentation.onnx
8f2383e4dd3cfbb4553ea8718107fc0423210dc964f9f4280604804ed2552fa4  face_detection_yunet_2023mar.onnx
```

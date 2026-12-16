onmessage = (event) => {
  const values = event.data;
  const sum = values.reduce((total, value) => total + value, 0);
  postMessage("worker:" + sum);
};
